//! Closed `FastFiles (UI) <-> FastFilesEngine` control-plane protocol (`UiMessageType` 1..=25).

use bitflags::bitflags;

use crate::frame::{FRAME_HEADER_SIZE, K_MAX_FRAME_SIZE};
use crate::storage_snapshot::K_STORAGE_SNAPSHOT_MAX_BYTES;

pub const K_MAX_PATH_LENGTH_CHARS: u16 = 32767;
pub const K_MAX_INDEXED_SEARCH_QUERY_LENGTH_CHARS: u16 = 4095;
pub const K_MAX_INDEXED_SEARCH_REQUEST_RESULTS: u32 = 10000;
pub const K_MAX_INDEXED_SEARCH_RESULT_COUNT: u32 = 4096;
pub const K_MAX_RELEASE_WATCH_PATHS: u32 = 1024;

const K_MAX_UI_PAYLOAD: usize = (K_MAX_FRAME_SIZE as usize) - FRAME_HEADER_SIZE;

#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UiMessageType {
    Subscribe = 1,
    SubscribeAck = 2,
    RequestDirectory = 3,
    DirectoryError = 4,
    NewGeneration = 5,
    EngineStatus = 6,
    ReloadIndexingConfig = 7,
    RequestUnavailableVolumes = 8,
    UnavailableVolumes = 9,
    ForgetUnavailableVolume = 10,
    ForgetUnavailableVolumeResult = 11,
    RequestFolderAggregate = 12,
    FolderAggregateResult = 13,
    RequestVolumeStatus = 14,
    VolumeStatus = 15,
    SetIndexingPaused = 16,
    RequestIndexedSearch = 17,
    IndexedSearchResult = 18,
    CancelIndexedSearch = 19,
    FolderAggregateResultV2 = 20,
    IndexedSearchResultV2 = 21,
    ReleaseDirectoryWatches = 22,
    ReleaseDirectoryWatchesAck = 23,
    RequestStorageSnapshot = 24,
    StorageSnapshotReady = 25,
}

impl UiMessageType {
    #[must_use]
    pub const fn from_u16(raw: u16) -> Option<Self> {
        match raw {
            1 => Some(Self::Subscribe),
            2 => Some(Self::SubscribeAck),
            3 => Some(Self::RequestDirectory),
            4 => Some(Self::DirectoryError),
            5 => Some(Self::NewGeneration),
            6 => Some(Self::EngineStatus),
            7 => Some(Self::ReloadIndexingConfig),
            8 => Some(Self::RequestUnavailableVolumes),
            9 => Some(Self::UnavailableVolumes),
            10 => Some(Self::ForgetUnavailableVolume),
            11 => Some(Self::ForgetUnavailableVolumeResult),
            12 => Some(Self::RequestFolderAggregate),
            13 => Some(Self::FolderAggregateResult),
            14 => Some(Self::RequestVolumeStatus),
            15 => Some(Self::VolumeStatus),
            16 => Some(Self::SetIndexingPaused),
            17 => Some(Self::RequestIndexedSearch),
            18 => Some(Self::IndexedSearchResult),
            19 => Some(Self::CancelIndexedSearch),
            20 => Some(Self::FolderAggregateResultV2),
            21 => Some(Self::IndexedSearchResultV2),
            22 => Some(Self::ReleaseDirectoryWatches),
            23 => Some(Self::ReleaseDirectoryWatchesAck),
            24 => Some(Self::RequestStorageSnapshot),
            25 => Some(Self::StorageSnapshotReady),
            _ => None,
        }
    }

    #[must_use]
    pub const fn to_u16(self) -> u16 {
        self as u16
    }
}

#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DirectoryErrorReason {
    AccessDenied = 1,
    NoLongerAvailable = 2,
    PublishFailed = 3,
    EnumerationFailed = 4,
}

impl DirectoryErrorReason {
    #[must_use]
    pub const fn from_u16(raw: u16) -> Option<Self> {
        match raw {
            1 => Some(Self::AccessDenied),
            2 => Some(Self::NoLongerAvailable),
            3 => Some(Self::PublishFailed),
            4 => Some(Self::EnumerationFailed),
            _ => None,
        }
    }
}

#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrivilegedPathStatus {
    Unavailable = 1,
    Active = 2,
}

impl PrivilegedPathStatus {
    #[must_use]
    pub const fn from_u16(raw: u16) -> Option<Self> {
        match raw {
            1 => Some(Self::Unavailable),
            2 => Some(Self::Active),
            _ => None,
        }
    }
}

#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ForgetUnavailableVolumeStatus {
    Removed = 1,
    NotFound = 2,
    VolumeAvailable = 3,
    Failed = 4,
}

impl ForgetUnavailableVolumeStatus {
    #[must_use]
    pub const fn from_u16(raw: u16) -> Option<Self> {
        match raw {
            1 => Some(Self::Removed),
            2 => Some(Self::NotFound),
            3 => Some(Self::VolumeAvailable),
            4 => Some(Self::Failed),
            _ => None,
        }
    }
}

#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FolderAggregateStatus {
    Resolved = 1,
    Pending = 2,
    NotFound = 3,
    Incomplete = 4,
}

impl FolderAggregateStatus {
    #[must_use]
    pub const fn from_u16(raw: u16) -> Option<Self> {
        match raw {
            1 => Some(Self::Resolved),
            2 => Some(Self::Pending),
            3 => Some(Self::NotFound),
            4 => Some(Self::Incomplete),
            _ => None,
        }
    }
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
    pub struct VolumeStatusFlags: u8 {
        const REACHABLE = 1 << 0;
        const SCANNING = 1 << 1;
        const NEEDS_RECONCILIATION = 1 << 2;
        const PARTIALLY_INDEXED = 1 << 3;
        const PAUSED = 1 << 4;
        const PENDING_DECISION = 1 << 5;
    }
}

#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IndexedSearchStatus {
    Completed = 1,
    Unavailable = 2,
    InvalidRequest = 3,
    Cancelled = 4,
}

impl IndexedSearchStatus {
    #[must_use]
    pub const fn from_u16(raw: u16) -> Option<Self> {
        match raw {
            1 => Some(Self::Completed),
            2 => Some(Self::Unavailable),
            3 => Some(Self::InvalidRequest),
            4 => Some(Self::Cancelled),
            _ => None,
        }
    }
}

#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StorageSnapshotStatus {
    Ready = 1,
    NotIndexed = 2,
    Failed = 3,
}

impl StorageSnapshotStatus {
    #[must_use]
    pub const fn from_u16(raw: u16) -> Option<Self> {
        match raw {
            1 => Some(Self::Ready),
            2 => Some(Self::NotIndexed),
            3 => Some(Self::Failed),
            _ => None,
        }
    }
}

#[must_use]
pub const fn is_ui_path_length_valid(length_chars: u16) -> bool {
    length_chars > 0 && length_chars <= K_MAX_PATH_LENGTH_CHARS
}

#[must_use]
pub const fn is_indexed_search_scope_valid(scope: u8) -> bool {
    scope <= 3
}

#[must_use]
pub const fn is_indexed_search_sort_valid(sort_field: u8) -> bool {
    sort_field <= 6
}

fn decode_utf16_le(bytes: &[u8]) -> Option<Vec<u16>> {
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for &chunk in bytes.as_chunks::<2>().0 {
        out.push(u16::from_le_bytes(chunk));
    }
    Some(out)
}

fn encode_utf16_le(units: &[u16], out: &mut Vec<u8>) {
    for &u in units {
        out.extend_from_slice(&u.to_le_bytes());
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscribeAckPayload {
    pub generation_id: u64,
    pub section_name: Vec<u16>,
}

impl SubscribeAckPayload {
    #[must_use]
    pub fn encode(&self) -> Option<Vec<u8>> {
        let len_chars = u16::try_from(self.section_name.len()).ok()?;
        if !is_ui_path_length_valid(len_chars) {
            return None;
        }
        let total = 10usize.checked_add(self.section_name.len().checked_mul(2)?)?;
        if total > K_MAX_UI_PAYLOAD {
            return None;
        }
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&self.generation_id.to_le_bytes());
        out.extend_from_slice(&len_chars.to_le_bytes());
        encode_utf16_le(&self.section_name, &mut out);
        Some(out)
    }

    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 10 || bytes.len() > K_MAX_UI_PAYLOAD {
            return None;
        }
        let generation_id = u64::from_le_bytes(bytes[0..8].try_into().ok()?);
        let len_chars = u16::from_le_bytes([bytes[8], bytes[9]]);
        if !is_ui_path_length_valid(len_chars) {
            return None;
        }
        let expected = 10usize.checked_add((len_chars as usize).checked_mul(2)?)?;
        if bytes.len() != expected {
            return None;
        }
        let section_name = decode_utf16_le(&bytes[10..])?;
        Some(Self {
            generation_id,
            section_name,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestDirectoryPayload {
    pub path: Vec<u16>,
}

impl RequestDirectoryPayload {
    #[must_use]
    pub fn encode(&self) -> Option<Vec<u8>> {
        let len_chars = u16::try_from(self.path.len()).ok()?;
        if !is_ui_path_length_valid(len_chars) {
            return None;
        }
        let total = 2usize.checked_add(self.path.len().checked_mul(2)?)?;
        if total > K_MAX_UI_PAYLOAD {
            return None;
        }
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&len_chars.to_le_bytes());
        encode_utf16_le(&self.path, &mut out);
        Some(out)
    }

    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 2 || bytes.len() > K_MAX_UI_PAYLOAD {
            return None;
        }
        let len_chars = u16::from_le_bytes([bytes[0], bytes[1]]);
        if !is_ui_path_length_valid(len_chars) {
            return None;
        }
        let expected = 2usize.checked_add((len_chars as usize).checked_mul(2)?)?;
        if bytes.len() != expected {
            return None;
        }
        Some(Self {
            path: decode_utf16_le(&bytes[2..])?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryErrorPayload {
    pub reason: DirectoryErrorReason,
    pub path: Vec<u16>,
}

impl DirectoryErrorPayload {
    #[must_use]
    pub fn encode(&self) -> Option<Vec<u8>> {
        let len_chars = u16::try_from(self.path.len()).ok()?;
        if !is_ui_path_length_valid(len_chars) {
            return None;
        }
        let total = 4usize.checked_add(self.path.len().checked_mul(2)?)?;
        if total > K_MAX_UI_PAYLOAD {
            return None;
        }
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&(self.reason as u16).to_le_bytes());
        out.extend_from_slice(&len_chars.to_le_bytes());
        encode_utf16_le(&self.path, &mut out);
        Some(out)
    }

    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 4 || bytes.len() > K_MAX_UI_PAYLOAD {
            return None;
        }
        let reason = DirectoryErrorReason::from_u16(u16::from_le_bytes([bytes[0], bytes[1]]))?;
        let len_chars = u16::from_le_bytes([bytes[2], bytes[3]]);
        if !is_ui_path_length_valid(len_chars) {
            return None;
        }
        let expected = 4usize.checked_add((len_chars as usize).checked_mul(2)?)?;
        if bytes.len() != expected {
            return None;
        }
        Some(Self {
            reason,
            path: decode_utf16_le(&bytes[4..])?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NewGenerationPayload {
    pub generation_id: u64,
}

impl NewGenerationPayload {
    pub const WIRE_SIZE: usize = 8;

    #[must_use]
    pub const fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        self.generation_id.to_le_bytes()
    }

    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let arr: [u8; 8] = bytes.try_into().ok()?;
        Some(Self {
            generation_id: u64::from_le_bytes(arr),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineStatusPayload {
    pub status: PrivilegedPathStatus,
}

impl EngineStatusPayload {
    pub const WIRE_SIZE: usize = 2;

    #[must_use]
    pub const fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        (self.status as u16).to_le_bytes()
    }

    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let arr: [u8; 2] = bytes.try_into().ok()?;
        let status = PrivilegedPathStatus::from_u16(u16::from_le_bytes(arr))?;
        Some(Self { status })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnavailableVolumeRecord {
    pub volume_row_id: i64,
    pub volume_guid: [u8; 16],
    pub serial_number: u32,
    pub entry_count: u64,
}

impl UnavailableVolumeRecord {
    pub const WIRE_SIZE: usize = 36;

    #[must_use]
    pub fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        let mut out = [0u8; Self::WIRE_SIZE];
        out[0..8].copy_from_slice(&self.volume_row_id.to_le_bytes());
        out[8..24].copy_from_slice(&self.volume_guid);
        out[24..28].copy_from_slice(&self.serial_number.to_le_bytes());
        out[28..36].copy_from_slice(&self.entry_count.to_le_bytes());
        out
    }

    #[must_use]
    pub fn from_le_bytes(bytes: [u8; Self::WIRE_SIZE]) -> Self {
        let mut volume_guid = [0u8; 16];
        volume_guid.copy_from_slice(&bytes[8..24]);
        Self {
            volume_row_id: i64::from_le_bytes(bytes[0..8].try_into().unwrap_or([0; 8])),
            volume_guid,
            serial_number: u32::from_le_bytes(bytes[24..28].try_into().unwrap_or([0; 4])),
            entry_count: u64::from_le_bytes(bytes[28..36].try_into().unwrap_or([0; 8])),
        }
    }
}

#[must_use]
pub fn encode_unavailable_volumes(records: &[UnavailableVolumeRecord]) -> Option<Vec<u8>> {
    let count = u32::try_from(records.len()).ok()?;
    let total = 4usize.checked_add(
        records
            .len()
            .checked_mul(UnavailableVolumeRecord::WIRE_SIZE)?,
    )?;
    if total > K_MAX_UI_PAYLOAD {
        return None;
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&count.to_le_bytes());
    for rec in records {
        out.extend_from_slice(&rec.to_le_bytes());
    }
    Some(out)
}

#[must_use]
pub fn decode_unavailable_volumes(bytes: &[u8]) -> Option<Vec<UnavailableVolumeRecord>> {
    if bytes.len() < 4 || bytes.len() > K_MAX_UI_PAYLOAD {
        return None;
    }
    let count = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    let body = &bytes[4..];
    let expected = (count as u64).checked_mul(UnavailableVolumeRecord::WIRE_SIZE as u64)?;
    if expected != body.len() as u64 {
        return None;
    }
    let mut out = Vec::with_capacity(count as usize);
    for &arr in body.as_chunks::<{ UnavailableVolumeRecord::WIRE_SIZE }>().0 {
        out.push(UnavailableVolumeRecord::from_le_bytes(arr));
    }
    Some(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForgetUnavailableVolumePayload {
    pub volume_row_id: i64,
}

impl ForgetUnavailableVolumePayload {
    pub const WIRE_SIZE: usize = 8;

    #[must_use]
    pub const fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        self.volume_row_id.to_le_bytes()
    }

    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let arr: [u8; 8] = bytes.try_into().ok()?;
        Some(Self {
            volume_row_id: i64::from_le_bytes(arr),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForgetUnavailableVolumeResultPayload {
    pub volume_row_id: i64,
    pub status: ForgetUnavailableVolumeStatus,
}

impl ForgetUnavailableVolumeResultPayload {
    pub const WIRE_SIZE: usize = 10;

    #[must_use]
    pub fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        let mut out = [0u8; Self::WIRE_SIZE];
        out[0..8].copy_from_slice(&self.volume_row_id.to_le_bytes());
        out[8..10].copy_from_slice(&(self.status as u16).to_le_bytes());
        out
    }

    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let arr: [u8; Self::WIRE_SIZE] = bytes.try_into().ok()?;
        let status = ForgetUnavailableVolumeStatus::from_u16(u16::from_le_bytes([arr[8], arr[9]]))?;
        Some(Self {
            volume_row_id: i64::from_le_bytes(arr[0..8].try_into().ok()?),
            status,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestFolderAggregatePayload {
    pub request_id: u64,
    pub volume_row_id: i64,
    pub parent_frn_low: u64,
    pub parent_frn_high: u64,
}

impl RequestFolderAggregatePayload {
    pub const WIRE_SIZE: usize = 32;

    #[must_use]
    pub fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        let mut out = [0u8; Self::WIRE_SIZE];
        out[0..8].copy_from_slice(&self.request_id.to_le_bytes());
        out[8..16].copy_from_slice(&self.volume_row_id.to_le_bytes());
        out[16..24].copy_from_slice(&self.parent_frn_low.to_le_bytes());
        out[24..32].copy_from_slice(&self.parent_frn_high.to_le_bytes());
        out
    }

    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let arr: [u8; Self::WIRE_SIZE] = bytes.try_into().ok()?;
        Some(Self {
            request_id: u64::from_le_bytes(arr[0..8].try_into().ok()?),
            volume_row_id: i64::from_le_bytes(arr[8..16].try_into().ok()?),
            parent_frn_low: u64::from_le_bytes(arr[16..24].try_into().ok()?),
            parent_frn_high: u64::from_le_bytes(arr[24..32].try_into().ok()?),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FolderAggregateResultPayload {
    pub request_id: u64,
    pub status: FolderAggregateStatus,
    pub item_count: u64,
    pub total_size_bytes: u64,
}

impl FolderAggregateResultPayload {
    pub const WIRE_SIZE: usize = 26;

    #[must_use]
    pub fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        let mut out = [0u8; Self::WIRE_SIZE];
        out[0..8].copy_from_slice(&self.request_id.to_le_bytes());
        out[8..10].copy_from_slice(&(self.status as u16).to_le_bytes());
        out[10..18].copy_from_slice(&self.item_count.to_le_bytes());
        out[18..26].copy_from_slice(&self.total_size_bytes.to_le_bytes());
        out
    }

    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let arr: [u8; Self::WIRE_SIZE] = bytes.try_into().ok()?;
        let status = FolderAggregateStatus::from_u16(u16::from_le_bytes([arr[8], arr[9]]))?;
        Some(Self {
            request_id: u64::from_le_bytes(arr[0..8].try_into().ok()?),
            status,
            item_count: u64::from_le_bytes(arr[10..18].try_into().ok()?),
            total_size_bytes: u64::from_le_bytes(arr[18..26].try_into().ok()?),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FolderAggregateResultV2Payload {
    pub request_id: u64,
    pub status: FolderAggregateStatus,
    pub item_count: u64,
    pub total_size_bytes: u64,
    pub total_allocated_size_bytes: u64,
    pub allocated_bytes_known_count: u64,
    pub allocated_bytes_total_count: u64,
}

impl FolderAggregateResultV2Payload {
    pub const WIRE_SIZE: usize = 50;

    #[must_use]
    pub fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        let mut out = [0u8; Self::WIRE_SIZE];
        out[0..8].copy_from_slice(&self.request_id.to_le_bytes());
        out[8..10].copy_from_slice(&(self.status as u16).to_le_bytes());
        out[10..18].copy_from_slice(&self.item_count.to_le_bytes());
        out[18..26].copy_from_slice(&self.total_size_bytes.to_le_bytes());
        out[26..34].copy_from_slice(&self.total_allocated_size_bytes.to_le_bytes());
        out[34..42].copy_from_slice(&self.allocated_bytes_known_count.to_le_bytes());
        out[42..50].copy_from_slice(&self.allocated_bytes_total_count.to_le_bytes());
        out
    }

    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let arr: [u8; Self::WIRE_SIZE] = bytes.try_into().ok()?;
        let status = FolderAggregateStatus::from_u16(u16::from_le_bytes([arr[8], arr[9]]))?;
        Some(Self {
            request_id: u64::from_le_bytes(arr[0..8].try_into().ok()?),
            status,
            item_count: u64::from_le_bytes(arr[10..18].try_into().ok()?),
            total_size_bytes: u64::from_le_bytes(arr[18..26].try_into().ok()?),
            total_allocated_size_bytes: u64::from_le_bytes(arr[26..34].try_into().ok()?),
            allocated_bytes_known_count: u64::from_le_bytes(arr[34..42].try_into().ok()?),
            allocated_bytes_total_count: u64::from_le_bytes(arr[42..50].try_into().ok()?),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeStatusRecord {
    pub drive_letter: u8,
    pub flags: u8,
}

impl VolumeStatusRecord {
    pub const WIRE_SIZE: usize = 2;
}

#[must_use]
pub fn encode_volume_status(records: &[VolumeStatusRecord]) -> Option<Vec<u8>> {
    let count = u32::try_from(records.len()).ok()?;
    let total = 4usize.checked_add(records.len().checked_mul(VolumeStatusRecord::WIRE_SIZE)?)?;
    if total > K_MAX_UI_PAYLOAD {
        return None;
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&count.to_le_bytes());
    for r in records {
        out.push(r.drive_letter);
        out.push(r.flags);
    }
    Some(out)
}

#[must_use]
pub fn decode_volume_status(bytes: &[u8]) -> Option<Vec<VolumeStatusRecord>> {
    if bytes.len() < 4 || bytes.len() > K_MAX_UI_PAYLOAD {
        return None;
    }
    let count = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    let body = &bytes[4..];
    let expected = (count as u64).checked_mul(VolumeStatusRecord::WIRE_SIZE as u64)?;
    if expected != body.len() as u64 {
        return None;
    }
    let mut out = Vec::with_capacity(count as usize);
    for &chunk in body.as_chunks::<{ VolumeStatusRecord::WIRE_SIZE }>().0 {
        out.push(VolumeStatusRecord {
            drive_letter: chunk[0],
            flags: chunk[1],
        });
    }
    Some(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetIndexingPausedPayload {
    pub scope: u8,
    pub paused: bool,
}

impl SetIndexingPausedPayload {
    pub const WIRE_SIZE: usize = 2;

    #[must_use]
    pub const fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        [self.scope, self.paused as u8]
    }

    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let arr: [u8; 2] = bytes.try_into().ok()?;
        if arr[1] > 1 {
            return None;
        }
        Some(Self {
            scope: arr[0],
            paused: arr[1] != 0,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CancelIndexedSearchPayload {
    pub request_id: u64,
}

impl CancelIndexedSearchPayload {
    pub const WIRE_SIZE: usize = 8;

    #[must_use]
    pub const fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        self.request_id.to_le_bytes()
    }

    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let arr: [u8; 8] = bytes.try_into().ok()?;
        Some(Self {
            request_id: u64::from_le_bytes(arr),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IndexedSearchRequest {
    pub request_id: u64,
    pub scope: u8,
    pub sort_field: u8,
    pub descending: bool,
    pub max_results: u32,
    pub query: Vec<u16>,
    pub scope_path: Vec<u16>,
}

const INDEXED_SEARCH_REQUEST_HEADER_SIZE: usize = 20;
const INDEXED_SEARCH_RESULT_HEADER_SIZE: usize = 16;
const INDEXED_SEARCH_CANDIDATE_V1_HEADER_SIZE: usize = 56;
const INDEXED_SEARCH_CANDIDATE_V2_HEADER_SIZE: usize = 64;

#[must_use]
pub fn parse_indexed_search_request(payload: &[u8]) -> Option<IndexedSearchRequest> {
    if payload.len() < INDEXED_SEARCH_REQUEST_HEADER_SIZE || payload.len() > K_MAX_UI_PAYLOAD {
        return None;
    }
    let request_id = u64::from_le_bytes(payload[0..8].try_into().ok()?);
    let scope = payload[8];
    let sort_field = payload[9];
    let descending = payload[10];
    let reserved = payload[11];
    let query_len_chars = u16::from_le_bytes([payload[12], payload[13]]);
    let scope_path_len_chars = u16::from_le_bytes([payload[14], payload[15]]);
    let max_results = u32::from_le_bytes(payload[16..20].try_into().ok()?);

    if request_id == 0
        || reserved != 0
        || descending > 1
        || !is_indexed_search_scope_valid(scope)
        || !is_indexed_search_sort_valid(sort_field)
        || !is_ui_path_length_valid(query_len_chars)
        || query_len_chars > K_MAX_INDEXED_SEARCH_QUERY_LENGTH_CHARS
        || scope_path_len_chars > K_MAX_PATH_LENGTH_CHARS
        || max_results == 0
        || max_results > K_MAX_INDEXED_SEARCH_REQUEST_RESULTS
    {
        return None;
    }

    let query_bytes = (query_len_chars as usize).checked_mul(2)?;
    let path_bytes = (scope_path_len_chars as usize).checked_mul(2)?;
    let expected = INDEXED_SEARCH_REQUEST_HEADER_SIZE
        .checked_add(query_bytes)?
        .checked_add(path_bytes)?;
    if expected != payload.len() {
        return None;
    }

    let query = decode_utf16_le(&payload[20..20 + query_bytes])?;
    let scope_path = decode_utf16_le(&payload[20 + query_bytes..])?;
    Some(IndexedSearchRequest {
        request_id,
        scope,
        sort_field,
        descending: descending != 0,
        max_results,
        query,
        scope_path,
    })
}

#[must_use]
pub fn serialize_indexed_search_request(request: &IndexedSearchRequest) -> Option<Vec<u8>> {
    if request.request_id == 0
        || !is_indexed_search_scope_valid(request.scope)
        || !is_indexed_search_sort_valid(request.sort_field)
        || request.query.is_empty()
        || request.query.len() > K_MAX_INDEXED_SEARCH_QUERY_LENGTH_CHARS as usize
        || request.scope_path.len() > K_MAX_PATH_LENGTH_CHARS as usize
        || request.max_results == 0
        || request.max_results > K_MAX_INDEXED_SEARCH_REQUEST_RESULTS
    {
        return None;
    }
    let query_len = u16::try_from(request.query.len()).ok()?;
    let path_len = u16::try_from(request.scope_path.len()).ok()?;
    let total = INDEXED_SEARCH_REQUEST_HEADER_SIZE
        .checked_add(request.query.len().checked_mul(2)?)?
        .checked_add(request.scope_path.len().checked_mul(2)?)?;
    if total > K_MAX_UI_PAYLOAD {
        return None;
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&request.request_id.to_le_bytes());
    out.push(request.scope);
    out.push(request.sort_field);
    out.push(u8::from(request.descending));
    out.push(0);
    out.extend_from_slice(&query_len.to_le_bytes());
    out.extend_from_slice(&path_len.to_le_bytes());
    out.extend_from_slice(&request.max_results.to_le_bytes());
    encode_utf16_le(&request.query, &mut out);
    encode_utf16_le(&request.scope_path, &mut out);
    Some(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedSearchCandidate {
    pub name: Vec<u16>,
    pub folder: Vec<u16>,
    pub size_bytes: u64,
    pub modified_time: u64,
    pub is_directory: bool,
    pub created_time: u64,
    pub volume_id: i64,
    pub id: u64,
    pub parent_id: u64,
    pub persistent_indexed: bool,
    pub allocated_size_bytes: u64,
    pub allocated_size_known: bool,
}

impl Default for IndexedSearchCandidate {
    fn default() -> Self {
        Self {
            name: Vec::new(),
            folder: Vec::new(),
            size_bytes: 0,
            modified_time: 0,
            is_directory: false,
            created_time: 0,
            volume_id: 0,
            id: 0,
            parent_id: 0,
            persistent_indexed: true,
            allocated_size_bytes: 0,
            allocated_size_known: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedSearchResponse {
    pub request_id: u64,
    pub status: IndexedSearchStatus,
    pub truncated: bool,
    pub candidates: Vec<IndexedSearchCandidate>,
}

impl Default for IndexedSearchResponse {
    fn default() -> Self {
        Self {
            request_id: 0,
            status: IndexedSearchStatus::Unavailable,
            truncated: false,
            candidates: Vec::new(),
        }
    }
}

fn parse_search_response_impl(payload: &[u8], v2: bool) -> Option<IndexedSearchResponse> {
    if payload.len() < INDEXED_SEARCH_RESULT_HEADER_SIZE || payload.len() > K_MAX_UI_PAYLOAD {
        return None;
    }
    let request_id = u64::from_le_bytes(payload[0..8].try_into().ok()?);
    let status = IndexedSearchStatus::from_u16(u16::from_le_bytes([payload[8], payload[9]]))?;
    let truncated_byte = payload[10];
    let reserved = payload[11];
    let count = u32::from_le_bytes(payload[12..16].try_into().ok()?);

    if request_id == 0
        || truncated_byte > 1
        || reserved != 0
        || count > K_MAX_INDEXED_SEARCH_RESULT_COUNT
    {
        return None;
    }
    if status != IndexedSearchStatus::Completed && count > 0 {
        return None;
    }

    let fixed_size = if v2 {
        INDEXED_SEARCH_CANDIDATE_V2_HEADER_SIZE
    } else {
        INDEXED_SEARCH_CANDIDATE_V1_HEADER_SIZE
    };
    let min_candidate_bytes = (fixed_size as u64) + 2;
    let body_bytes = (payload.len() - INDEXED_SEARCH_RESULT_HEADER_SIZE) as u64;
    if (count as u64).checked_mul(min_candidate_bytes)? > body_bytes {
        return None;
    }

    let mut candidates = Vec::new();
    candidates.try_reserve_exact(count as usize).ok()?;

    let mut offset = INDEXED_SEARCH_RESULT_HEADER_SIZE;
    for _ in 0..count {
        let fixed_end = offset.checked_add(fixed_size)?;
        let hdr = payload.get(offset..fixed_end)?;

        let name_len = u16::from_le_bytes([hdr[0], hdr[1]]);
        let folder_len = u16::from_le_bytes([hdr[2], hdr[3]]);
        let flags = hdr[4];
        if name_len == 0
            || name_len > K_MAX_PATH_LENGTH_CHARS
            || folder_len > K_MAX_PATH_LENGTH_CHARS
            || hdr[5] != 0
            || hdr[6] != 0
            || hdr[7] != 0
        {
            return None;
        }
        let allowed_mask = if v2 { 0x07 } else { 0x03 };
        if (flags & !allowed_mask) != 0 {
            return None;
        }

        let volume_id = i64::from_le_bytes(hdr[8..16].try_into().ok()?);
        let id = u64::from_le_bytes(hdr[16..24].try_into().ok()?);
        let parent_id = u64::from_le_bytes(hdr[24..32].try_into().ok()?);
        let size_bytes = u64::from_le_bytes(hdr[32..40].try_into().ok()?);
        let modified_time = u64::from_le_bytes(hdr[40..48].try_into().ok()?);
        let created_time = u64::from_le_bytes(hdr[48..56].try_into().ok()?);

        let (allocated_size_bytes, allocated_size_known) = if v2 {
            let alloc = u64::from_le_bytes(hdr[56..64].try_into().ok()?);
            let known = (flags & 0x04) != 0;
            if !known && alloc != 0 {
                return None;
            }
            (alloc, known)
        } else {
            (0, false)
        };

        let name_bytes = (name_len as usize).checked_mul(2)?;
        let folder_bytes = (folder_len as usize).checked_mul(2)?;
        let name_end = fixed_end.checked_add(name_bytes)?;
        let folder_end = name_end.checked_add(folder_bytes)?;
        let name = decode_utf16_le(payload.get(fixed_end..name_end)?)?;
        let folder = decode_utf16_le(payload.get(name_end..folder_end)?)?;

        candidates.push(IndexedSearchCandidate {
            name,
            folder,
            size_bytes,
            modified_time,
            is_directory: (flags & 0x01) != 0,
            created_time,
            volume_id,
            id,
            parent_id,
            persistent_indexed: (flags & 0x02) != 0,
            allocated_size_bytes,
            allocated_size_known,
        });
        offset = folder_end;
    }

    if offset != payload.len() {
        return None;
    }

    Some(IndexedSearchResponse {
        request_id,
        status,
        truncated: truncated_byte != 0,
        candidates,
    })
}

fn serialize_search_response_impl(
    response: &IndexedSearchResponse,
    v2: bool,
) -> Option<(Vec<u8>, bool)> {
    if response.request_id == 0
        || response.candidates.len() > K_MAX_INDEXED_SEARCH_RESULT_COUNT as usize
        || (response.status != IndexedSearchStatus::Completed && !response.candidates.is_empty())
    {
        return None;
    }

    let fixed_size = if v2 {
        INDEXED_SEARCH_CANDIDATE_V2_HEADER_SIZE
    } else {
        INDEXED_SEARCH_CANDIDATE_V1_HEADER_SIZE
    };

    let mut payload = vec![0u8; INDEXED_SEARCH_RESULT_HEADER_SIZE];
    let mut count = 0u32;
    let mut truncated = response.truncated;

    for c in &response.candidates {
        if c.name.is_empty()
            || c.name.len() > K_MAX_PATH_LENGTH_CHARS as usize
            || c.folder.len() > K_MAX_PATH_LENGTH_CHARS as usize
        {
            return None;
        }
        let name_len = c.name.len() as u16;
        let folder_len = c.folder.len() as u16;
        let name_bytes = c.name.len() * 2;
        let folder_bytes = c.folder.len() * 2;
        let candidate_bytes = fixed_size
            .checked_add(name_bytes)?
            .checked_add(folder_bytes)?;
        if candidate_bytes > K_MAX_UI_PAYLOAD - payload.len() {
            truncated = true;
            break;
        }

        let mut flags = u8::from(c.is_directory) | (if c.persistent_indexed { 0x02 } else { 0 });
        if v2 && c.allocated_size_known {
            flags |= 0x04;
        }

        payload.extend_from_slice(&name_len.to_le_bytes());
        payload.extend_from_slice(&folder_len.to_le_bytes());
        payload.push(flags);
        payload.extend_from_slice(&[0u8; 3]);
        payload.extend_from_slice(&c.volume_id.to_le_bytes());
        payload.extend_from_slice(&c.id.to_le_bytes());
        payload.extend_from_slice(&c.parent_id.to_le_bytes());
        payload.extend_from_slice(&c.size_bytes.to_le_bytes());
        payload.extend_from_slice(&c.modified_time.to_le_bytes());
        payload.extend_from_slice(&c.created_time.to_le_bytes());
        if v2 {
            let alloc = if c.allocated_size_known {
                c.allocated_size_bytes
            } else {
                0
            };
            payload.extend_from_slice(&alloc.to_le_bytes());
        }
        encode_utf16_le(&c.name, &mut payload);
        encode_utf16_le(&c.folder, &mut payload);
        count += 1;
    }

    if (count as usize) < response.candidates.len() {
        truncated = true;
    }

    payload[0..8].copy_from_slice(&response.request_id.to_le_bytes());
    payload[8..10].copy_from_slice(&(response.status as u16).to_le_bytes());
    payload[10] = u8::from(truncated);
    payload[11] = 0;
    payload[12..16].copy_from_slice(&count.to_le_bytes());

    Some((payload, truncated))
}

#[must_use]
pub fn parse_indexed_search_response(payload: &[u8]) -> Option<IndexedSearchResponse> {
    parse_search_response_impl(payload, false)
}

#[must_use]
pub fn parse_indexed_search_response_v2(payload: &[u8]) -> Option<IndexedSearchResponse> {
    parse_search_response_impl(payload, true)
}

#[must_use]
pub fn serialize_indexed_search_response(
    response: &IndexedSearchResponse,
) -> Option<(Vec<u8>, bool)> {
    serialize_search_response_impl(response, false)
}

#[must_use]
pub fn serialize_indexed_search_response_v2(
    response: &IndexedSearchResponse,
) -> Option<(Vec<u8>, bool)> {
    serialize_search_response_impl(response, true)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseDirectoryWatchesRequest {
    pub request_id: u64,
    pub paths: Vec<Vec<u16>>,
}

#[must_use]
pub fn parse_release_directory_watches_request(
    payload: &[u8],
) -> Option<ReleaseDirectoryWatchesRequest> {
    if payload.len() < 12 || payload.len() > K_MAX_UI_PAYLOAD {
        return None;
    }
    let request_id = u64::from_le_bytes(payload[0..8].try_into().ok()?);
    let path_count = u32::from_le_bytes(payload[8..12].try_into().ok()?);
    if path_count > K_MAX_RELEASE_WATCH_PATHS {
        return None;
    }
    let body_bytes = (payload.len() - 12) as u64;
    if (path_count as u64).checked_mul(4)? > body_bytes {
        return None;
    }
    let mut paths = Vec::new();
    paths.try_reserve_exact(path_count as usize).ok()?;
    let mut offset = 12usize;
    for _ in 0..path_count {
        let len_end = offset.checked_add(2)?;
        let len_slice = payload.get(offset..len_end)?;
        let len_chars = u16::from_le_bytes([len_slice[0], len_slice[1]]);
        if !is_ui_path_length_valid(len_chars) {
            return None;
        }
        let path_bytes = (len_chars as usize).checked_mul(2)?;
        let entry_end = len_end.checked_add(path_bytes)?;
        let path = decode_utf16_le(payload.get(len_end..entry_end)?)?;
        paths.push(path);
        offset = entry_end;
    }
    if offset != payload.len() {
        return None;
    }
    Some(ReleaseDirectoryWatchesRequest { request_id, paths })
}

#[must_use]
pub fn serialize_release_directory_watches_request(
    request_id: u64,
    paths: &[Vec<u16>],
) -> Option<Vec<u8>> {
    if paths.len() > K_MAX_RELEASE_WATCH_PATHS as usize {
        return None;
    }
    let mut out = Vec::with_capacity(12);
    out.extend_from_slice(&request_id.to_le_bytes());
    out.extend_from_slice(&(paths.len() as u32).to_le_bytes());
    for p in paths {
        let len_chars = u16::try_from(p.len()).ok()?;
        if !is_ui_path_length_valid(len_chars) {
            return None;
        }
        let add = 2usize.checked_add(p.len().checked_mul(2)?)?;
        if out.len().checked_add(add)? > K_MAX_UI_PAYLOAD {
            return None;
        }
        out.extend_from_slice(&len_chars.to_le_bytes());
        encode_utf16_le(p, &mut out);
    }
    Some(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseDirectoryWatchesAckPayload {
    pub request_id: u64,
    pub released_count: u32,
}

impl ReleaseDirectoryWatchesAckPayload {
    pub const WIRE_SIZE: usize = 12;

    #[must_use]
    pub fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        let mut out = [0u8; Self::WIRE_SIZE];
        out[0..8].copy_from_slice(&self.request_id.to_le_bytes());
        out[8..12].copy_from_slice(&self.released_count.to_le_bytes());
        out
    }

    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let arr: [u8; Self::WIRE_SIZE] = bytes.try_into().ok()?;
        Some(Self {
            request_id: u64::from_le_bytes(arr[0..8].try_into().ok()?),
            released_count: u32::from_le_bytes(arr[8..12].try_into().ok()?),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestStorageSnapshot {
    pub request_id: u64,
    pub scope_path: Vec<u16>,
}

#[must_use]
pub fn parse_request_storage_snapshot(payload: &[u8]) -> Option<RequestStorageSnapshot> {
    if payload.len() < 10 || payload.len() > K_MAX_UI_PAYLOAD {
        return None;
    }
    let request_id = u64::from_le_bytes(payload[0..8].try_into().ok()?);
    let len_chars = u16::from_le_bytes([payload[8], payload[9]]);
    if request_id == 0 || !is_ui_path_length_valid(len_chars) {
        return None;
    }
    let expected = 10usize.checked_add((len_chars as usize).checked_mul(2)?)?;
    if expected != payload.len() {
        return None;
    }
    Some(RequestStorageSnapshot {
        request_id,
        scope_path: decode_utf16_le(&payload[10..])?,
    })
}

#[must_use]
pub fn serialize_request_storage_snapshot(request: &RequestStorageSnapshot) -> Option<Vec<u8>> {
    if request.request_id == 0 {
        return None;
    }
    let len_chars = u16::try_from(request.scope_path.len()).ok()?;
    if !is_ui_path_length_valid(len_chars) {
        return None;
    }
    let total = 10usize.checked_add(request.scope_path.len().checked_mul(2)?)?;
    if total > K_MAX_UI_PAYLOAD {
        return None;
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&request.request_id.to_le_bytes());
    out.extend_from_slice(&len_chars.to_le_bytes());
    encode_utf16_le(&request.scope_path, &mut out);
    Some(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageSnapshotReady {
    pub request_id: u64,
    pub status: StorageSnapshotStatus,
    pub payload_bytes: u64,
    pub section_name: Vec<u16>,
}

#[must_use]
pub fn parse_storage_snapshot_ready(payload: &[u8]) -> Option<StorageSnapshotReady> {
    if payload.len() < 20 || payload.len() > K_MAX_UI_PAYLOAD {
        return None;
    }
    let request_id = u64::from_le_bytes(payload[0..8].try_into().ok()?);
    let status = StorageSnapshotStatus::from_u16(u16::from_le_bytes([payload[8], payload[9]]))?;
    let section_name_len = u16::from_le_bytes([payload[10], payload[11]]);
    let payload_bytes = u64::from_le_bytes(payload[12..20].try_into().ok()?);

    if request_id == 0 {
        return None;
    }
    match status {
        StorageSnapshotStatus::Ready => {
            if !is_ui_path_length_valid(section_name_len)
                || payload_bytes == 0
                || payload_bytes > K_STORAGE_SNAPSHOT_MAX_BYTES
            {
                return None;
            }
        }
        StorageSnapshotStatus::NotIndexed | StorageSnapshotStatus::Failed => {
            if section_name_len != 0 || payload_bytes != 0 {
                return None;
            }
        }
    }

    let expected = 20usize.checked_add((section_name_len as usize).checked_mul(2)?)?;
    if expected != payload.len() {
        return None;
    }
    let section_name = decode_utf16_le(&payload[20..])?;
    Some(StorageSnapshotReady {
        request_id,
        status,
        payload_bytes,
        section_name,
    })
}

#[must_use]
pub fn serialize_storage_snapshot_ready(response: &StorageSnapshotReady) -> Option<Vec<u8>> {
    if response.request_id == 0 {
        return None;
    }
    let (section_len, payload_bytes) = match response.status {
        StorageSnapshotStatus::Ready => {
            let len = u16::try_from(response.section_name.len()).ok()?;
            if !is_ui_path_length_valid(len)
                || response.payload_bytes == 0
                || response.payload_bytes > K_STORAGE_SNAPSHOT_MAX_BYTES
            {
                return None;
            }
            (len, response.payload_bytes)
        }
        StorageSnapshotStatus::NotIndexed | StorageSnapshotStatus::Failed => (0, 0),
    };

    let total = 20usize.checked_add((section_len as usize).checked_mul(2)?)?;
    if total > K_MAX_UI_PAYLOAD {
        return None;
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&response.request_id.to_le_bytes());
    out.extend_from_slice(&(response.status as u16).to_le_bytes());
    out.extend_from_slice(&section_len.to_le_bytes());
    out.extend_from_slice(&payload_bytes.to_le_bytes());
    if section_len > 0 {
        encode_utf16_le(&response.section_name, &mut out);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{
        FRAME_HEADER_SIZE, FrameHeader, FrameValidation, K_CURRENT_STRUCT_VERSION,
        validate_ui_frame,
    };

    #[test]
    fn closed_ui_frame_and_search_request() {
        assert_eq!(
            validate_ui_frame(&FrameHeader::new(
                FRAME_HEADER_SIZE as u32,
                K_CURRENT_STRUCT_VERSION,
                UiMessageType::Subscribe.to_u16()
            )),
            FrameValidation::Valid
        );
        assert_eq!(
            validate_ui_frame(&FrameHeader::new(
                K_MAX_FRAME_SIZE + 1,
                K_CURRENT_STRUCT_VERSION,
                1
            )),
            FrameValidation::RejectedOversizedFrame
        );
        assert_eq!(
            validate_ui_frame(&FrameHeader::new(
                FRAME_HEADER_SIZE as u32,
                K_CURRENT_STRUCT_VERSION,
                0
            )),
            FrameValidation::RejectedUnknownMessageType
        );
        assert_eq!(
            validate_ui_frame(&FrameHeader::new(
                FRAME_HEADER_SIZE as u32,
                K_CURRENT_STRUCT_VERSION,
                26
            )),
            FrameValidation::RejectedUnknownMessageType
        );
        assert_eq!(
            validate_ui_frame(&FrameHeader::new(FRAME_HEADER_SIZE as u32, 2, 1)),
            FrameValidation::RejectedUnsupportedStructVersion
        );

        let req = IndexedSearchRequest {
            request_id: 77,
            scope: 1,
            sort_field: 6,
            descending: true,
            max_results: 250,
            query: "ext:cpp size:>1kb".encode_utf16().collect(),
            scope_path: r"D:\Work\FastFiles".encode_utf16().collect(),
        };
        let bytes = serialize_indexed_search_request(&req).unwrap();
        assert_eq!(parse_indexed_search_request(&bytes), Some(req));

        let mut bad_sort = bytes.clone();
        bad_sort[9] = 7;
        assert!(parse_indexed_search_request(&bad_sort).is_none());

        let mut trailing = bytes;
        trailing.push(0);
        assert!(parse_indexed_search_request(&trailing).is_none());
    }

    #[test]
    fn search_response_v1_v2_and_watch_release() {
        let resp = IndexedSearchResponse {
            request_id: 9,
            status: IndexedSearchStatus::Completed,
            truncated: false,
            candidates: vec![
                IndexedSearchCandidate {
                    name: "known_zero.bin".encode_utf16().collect(),
                    folder: r"C:\Data".encode_utf16().collect(),
                    size_bytes: 0,
                    allocated_size_bytes: 0,
                    allocated_size_known: true,
                    volume_id: 1,
                    id: 101,
                    ..Default::default()
                },
                IndexedSearchCandidate {
                    name: "unknown_alloc.bin".encode_utf16().collect(),
                    folder: r"C:\Data".encode_utf16().collect(),
                    size_bytes: 512,
                    allocated_size_bytes: 9999, // must be zeroed on wire when unknown
                    allocated_size_known: false,
                    volume_id: 1,
                    id: 102,
                    ..Default::default()
                },
            ],
        };

        let (v2_bytes, trunc_v2) = serialize_indexed_search_response_v2(&resp).unwrap();
        assert!(!trunc_v2);
        let parsed_v2 = parse_indexed_search_response_v2(&v2_bytes).unwrap();
        assert!(parsed_v2.candidates[0].allocated_size_known);
        assert_eq!(parsed_v2.candidates[0].allocated_size_bytes, 0);
        assert!(!parsed_v2.candidates[1].allocated_size_known);
        assert_eq!(parsed_v2.candidates[1].allocated_size_bytes, 0);

        let (v1_bytes, _) = serialize_indexed_search_response(&resp).unwrap();
        let parsed_v1 = parse_indexed_search_response(&v1_bytes).unwrap();
        assert!(!parsed_v1.candidates[0].allocated_size_known);

        let paths = vec![
            r"C:\Alpha".encode_utf16().collect(),
            r"D:\Beta\Gamma".encode_utf16().collect(),
        ];
        let watch_bytes = serialize_release_directory_watches_request(42, &paths).unwrap();
        let parsed_watch = parse_release_directory_watches_request(&watch_bytes).unwrap();
        assert_eq!(parsed_watch.request_id, 42);
        assert_eq!(parsed_watch.paths, paths);

        let mut bad_watch = watch_bytes;
        bad_watch.push(1);
        assert!(parse_release_directory_watches_request(&bad_watch).is_none());
    }

    #[test]
    fn storage_snapshot_ready_invariants() {
        let ready = StorageSnapshotReady {
            request_id: 901,
            status: StorageSnapshotStatus::Ready,
            payload_bytes: 65536,
            section_name: r"Local\FastFiles.StorageSnapshot.1.inst.42"
                .encode_utf16()
                .collect(),
        };
        let bytes = serialize_storage_snapshot_ready(&ready).unwrap();
        assert_eq!(parse_storage_snapshot_ready(&bytes), Some(ready));

        // Ready with 0 payload_bytes rejected
        let mut bad_zero = bytes.clone();
        bad_zero[12..20].copy_from_slice(&0u64.to_le_bytes());
        assert!(parse_storage_snapshot_ready(&bad_zero).is_none());

        // NotIndexed must have 0 section_len and 0 payload_bytes
        let not_indexed = StorageSnapshotReady {
            request_id: 902,
            status: StorageSnapshotStatus::NotIndexed,
            payload_bytes: 123,
            section_name: vec![u16::from(b'X')],
        };
        let ni_bytes = serialize_storage_snapshot_ready(&not_indexed).unwrap();
        let parsed_ni = parse_storage_snapshot_ready(&ni_bytes).unwrap();
        assert_eq!(parsed_ni.payload_bytes, 0);
        assert!(parsed_ni.section_name.is_empty());

        let mut bad_ni = ni_bytes;
        bad_ni[12..20].copy_from_slice(&128u64.to_le_bytes());
        assert!(parse_storage_snapshot_ready(&bad_ni).is_none());
    }
}
