//! Closed `Engine <-> Service` command protocol (`MessageType` 1..=23 excluding 11).

use crate::frame::{FRAME_HEADER_SIZE, K_MAX_FRAME_SIZE};
use crate::version::ProtocolVersion;

/// Closed command enum for `FastFilesEngine <-> FastFilesIndexSvc`.
/// Note: discriminant `11` is intentionally unassigned and always rejected.
#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MessageType {
    Handshake = 1,
    HandshakeAck = 2,
    HandshakeReject = 3,
    IncompatibleVersion = 4,
    EnumerateVolumes = 5,
    VolumeList = 6,
    StartVolumeScan = 7,
    StopVolumeScan = 8,
    OpenUsnJournal = 9,
    CloseUsnJournal = 10,
    Heartbeat = 12,
    HeartbeatAck = 13,
    ScanRecordBatch = 14,
    ScanComplete = 15,
    UsnJournalOpened = 16,
    JournalRecordBatch = 17,
    JournalResumeInvalid = 18,
    JournalRecordBatchV2 = 19,
    ScanRecordBatchV2 = 20,
    JournalRecordBatchV3 = 21,
    ScanFailed = 22,
    ScanAttemptStarted = 23,
}

impl MessageType {
    #[must_use]
    pub const fn from_u16(raw: u16) -> Option<Self> {
        match raw {
            1 => Some(Self::Handshake),
            2 => Some(Self::HandshakeAck),
            3 => Some(Self::HandshakeReject),
            4 => Some(Self::IncompatibleVersion),
            5 => Some(Self::EnumerateVolumes),
            6 => Some(Self::VolumeList),
            7 => Some(Self::StartVolumeScan),
            8 => Some(Self::StopVolumeScan),
            9 => Some(Self::OpenUsnJournal),
            10 => Some(Self::CloseUsnJournal),
            12 => Some(Self::Heartbeat),
            13 => Some(Self::HeartbeatAck),
            14 => Some(Self::ScanRecordBatch),
            15 => Some(Self::ScanComplete),
            16 => Some(Self::UsnJournalOpened),
            17 => Some(Self::JournalRecordBatch),
            18 => Some(Self::JournalResumeInvalid),
            19 => Some(Self::JournalRecordBatchV2),
            20 => Some(Self::ScanRecordBatchV2),
            21 => Some(Self::JournalRecordBatchV3),
            22 => Some(Self::ScanFailed),
            23 => Some(Self::ScanAttemptStarted),
            _ => None,
        }
    }

    #[must_use]
    pub const fn to_u16(self) -> u16 {
        self as u16
    }
}

/// Opaque, service-assigned, connection-scoped volume identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VolumeId(pub u32);

/// Opaque, service-assigned USN journal identifier (`UsnJournalID`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JournalId(pub u64);

pub const K_MAX_SCAN_CURSOR_LENGTH_BYTES: u16 = 256;
pub const K_START_VOLUME_SCAN_LOW_PRIORITY: u16 = 0x0001;
pub const K_KNOWN_START_VOLUME_SCAN_FLAGS: u16 = K_START_VOLUME_SCAN_LOW_PRIORITY;

#[must_use]
pub const fn is_scan_cursor_length_valid(length_bytes: u16) -> bool {
    length_bytes <= K_MAX_SCAN_CURSOR_LENGTH_BYTES
}

#[must_use]
pub const fn are_start_volume_scan_flags_valid(flags: u16) -> bool {
    (flags & !K_KNOWN_START_VOLUME_SCAN_FLAGS) == 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandshakeRequest {
    pub client_version: ProtocolVersion,
}

impl HandshakeRequest {
    pub const WIRE_SIZE: usize = 4;

    #[must_use]
    pub const fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        self.client_version.to_le_bytes()
    }

    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let client_version = ProtocolVersion::decode(bytes)?;
        Some(Self { client_version })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandshakeAckPayload {
    pub negotiated_version: ProtocolVersion,
}

impl HandshakeAckPayload {
    pub const WIRE_SIZE: usize = 4;

    #[must_use]
    pub const fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        self.negotiated_version.to_le_bytes()
    }

    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let negotiated_version = ProtocolVersion::decode(bytes)?;
        Some(Self { negotiated_version })
    }
}

#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandshakeRejectReason {
    UnverifiedImagePath = 1,
    UnverifiedSignature = 2,
    NotAuthorizedGroup = 3,
}

impl HandshakeRejectReason {
    #[must_use]
    pub const fn from_u16(raw: u16) -> Option<Self> {
        match raw {
            1 => Some(Self::UnverifiedImagePath),
            2 => Some(Self::UnverifiedSignature),
            3 => Some(Self::NotAuthorizedGroup),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandshakeRejectPayload {
    pub reason: HandshakeRejectReason,
}

impl HandshakeRejectPayload {
    pub const WIRE_SIZE: usize = 2;

    #[must_use]
    pub const fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        (self.reason as u16).to_le_bytes()
    }

    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let arr: [u8; 2] = bytes.try_into().ok()?;
        let reason = HandshakeRejectReason::from_u16(u16::from_le_bytes(arr))?;
        Some(Self { reason })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IncompatibleVersionPayload {
    pub server_version: ProtocolVersion,
}

impl IncompatibleVersionPayload {
    pub const WIRE_SIZE: usize = 4;

    #[must_use]
    pub const fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        self.server_version.to_le_bytes()
    }

    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let server_version = ProtocolVersion::decode(bytes)?;
        Some(Self { server_version })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeInfo {
    pub id: VolumeId,
    pub drive_letter: u16,
}

impl VolumeInfo {
    pub const WIRE_SIZE: usize = 6;

    #[must_use]
    pub const fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        let id = self.id.0.to_le_bytes();
        let ch = self.drive_letter.to_le_bytes();
        [id[0], id[1], id[2], id[3], ch[0], ch[1]]
    }

    #[must_use]
    pub const fn from_le_bytes(bytes: [u8; Self::WIRE_SIZE]) -> Self {
        Self {
            id: VolumeId(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])),
            drive_letter: u16::from_le_bytes([bytes[4], bytes[5]]),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeList {
    pub volumes: Vec<VolumeInfo>,
}

impl VolumeList {
    #[must_use]
    pub fn encode(&self) -> Option<Vec<u8>> {
        let count = u32::try_from(self.volumes.len()).ok()?;
        let payload_len =
            4usize.checked_add(self.volumes.len().checked_mul(VolumeInfo::WIRE_SIZE)?)?;
        if payload_len > (K_MAX_FRAME_SIZE as usize) - FRAME_HEADER_SIZE {
            return None;
        }
        let mut out = Vec::with_capacity(payload_len);
        out.extend_from_slice(&count.to_le_bytes());
        for v in &self.volumes {
            out.extend_from_slice(&v.to_le_bytes());
        }
        Some(out)
    }

    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 4 || bytes.len() > (K_MAX_FRAME_SIZE as usize) - FRAME_HEADER_SIZE {
            return None;
        }
        let count = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
        let body = &bytes[4..];
        let expected_bytes = (count as u64).checked_mul(VolumeInfo::WIRE_SIZE as u64)?;
        if expected_bytes != body.len() as u64 {
            return None;
        }
        let mut volumes = Vec::with_capacity(count as usize);
        for &arr in body.as_chunks::<{ VolumeInfo::WIRE_SIZE }>().0 {
            volumes.push(VolumeInfo::from_le_bytes(arr));
        }
        Some(Self { volumes })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartVolumeScanRequestV1 {
    pub volume_id: VolumeId,
    pub resume_cursor_len: u16,
}

impl StartVolumeScanRequestV1 {
    pub const WIRE_SIZE: usize = 6;

    #[must_use]
    pub const fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        let v = self.volume_id.0.to_le_bytes();
        let l = self.resume_cursor_len.to_le_bytes();
        [v[0], v[1], v[2], v[3], l[0], l[1]]
    }

    #[must_use]
    pub const fn from_le_bytes(bytes: [u8; Self::WIRE_SIZE]) -> Self {
        Self {
            volume_id: VolumeId(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])),
            resume_cursor_len: u16::from_le_bytes([bytes[4], bytes[5]]),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartVolumeScanRequest {
    pub volume_id: VolumeId,
    pub flags: u16,
    pub resume_cursor: Vec<u8>,
}

impl StartVolumeScanRequest {
    pub const FIXED_WIRE_SIZE: usize = 8;

    #[must_use]
    pub fn encode(&self) -> Option<Vec<u8>> {
        if !are_start_volume_scan_flags_valid(self.flags) {
            return None;
        }
        let cursor_len = u16::try_from(self.resume_cursor.len()).ok()?;
        if !is_scan_cursor_length_valid(cursor_len) {
            return None;
        }
        let mut out = Vec::with_capacity(Self::FIXED_WIRE_SIZE + self.resume_cursor.len());
        out.extend_from_slice(&self.volume_id.0.to_le_bytes());
        out.extend_from_slice(&cursor_len.to_le_bytes());
        out.extend_from_slice(&self.flags.to_le_bytes());
        out.extend_from_slice(&self.resume_cursor);
        Some(out)
    }

    #[must_use]
    pub fn encode_v1(&self) -> Option<Vec<u8>> {
        let cursor_len = u16::try_from(self.resume_cursor.len()).ok()?;
        if !is_scan_cursor_length_valid(cursor_len) {
            return None;
        }
        let fixed = StartVolumeScanRequestV1 {
            volume_id: self.volume_id,
            resume_cursor_len: cursor_len,
        };
        let mut out =
            Vec::with_capacity(StartVolumeScanRequestV1::WIRE_SIZE + self.resume_cursor.len());
        out.extend_from_slice(&fixed.to_le_bytes());
        out.extend_from_slice(&self.resume_cursor);
        Some(out)
    }

    /// Decodes either V2 (`8B + cursor`) or legacy V1 (`6B + cursor`) payloads.
    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() >= Self::FIXED_WIRE_SIZE {
            let volume_id = VolumeId(u32::from_le_bytes(bytes[0..4].try_into().ok()?));
            let cursor_len = u16::from_le_bytes(bytes[4..6].try_into().ok()?);
            let flags = u16::from_le_bytes(bytes[6..8].try_into().ok()?);
            if is_scan_cursor_length_valid(cursor_len)
                && are_start_volume_scan_flags_valid(flags)
                && bytes.len() == Self::FIXED_WIRE_SIZE + (cursor_len as usize)
            {
                return Some(Self {
                    volume_id,
                    flags,
                    resume_cursor: bytes[Self::FIXED_WIRE_SIZE..].to_vec(),
                });
            }
        }
        if bytes.len() >= StartVolumeScanRequestV1::WIRE_SIZE {
            let fixed = StartVolumeScanRequestV1::from_le_bytes(
                bytes[..StartVolumeScanRequestV1::WIRE_SIZE]
                    .try_into()
                    .ok()?,
            );
            if is_scan_cursor_length_valid(fixed.resume_cursor_len)
                && bytes.len()
                    == StartVolumeScanRequestV1::WIRE_SIZE + (fixed.resume_cursor_len as usize)
            {
                return Some(Self {
                    volume_id: fixed.volume_id,
                    flags: 0,
                    resume_cursor: bytes[StartVolumeScanRequestV1::WIRE_SIZE..].to_vec(),
                });
            }
        }
        None
    }
}

macro_rules! define_volume_id_payload {
    ($name:ident) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct $name {
            pub volume_id: VolumeId,
        }

        impl $name {
            pub const WIRE_SIZE: usize = 4;

            #[must_use]
            pub const fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
                self.volume_id.0.to_le_bytes()
            }

            #[must_use]
            pub fn decode(bytes: &[u8]) -> Option<Self> {
                let arr: [u8; 4] = bytes.try_into().ok()?;
                Some(Self {
                    volume_id: VolumeId(u32::from_le_bytes(arr)),
                })
            }
        }
    };
}

define_volume_id_payload!(StopVolumeScanRequest);
define_volume_id_payload!(CloseUsnJournalRequest);
define_volume_id_payload!(ScanCompletePayload);
define_volume_id_payload!(ScanFailedPayload);
define_volume_id_payload!(ScanAttemptStartedPayload);
define_volume_id_payload!(JournalResumeInvalidPayload);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenUsnJournalRequest {
    pub volume_id: VolumeId,
    pub resume_usn: u64,
}

impl OpenUsnJournalRequest {
    pub const WIRE_SIZE: usize = 12;

    #[must_use]
    pub const fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        let v = self.volume_id.0.to_le_bytes();
        let u = self.resume_usn.to_le_bytes();
        [
            v[0], v[1], v[2], v[3], u[0], u[1], u[2], u[3], u[4], u[5], u[6], u[7],
        ]
    }

    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let arr: [u8; Self::WIRE_SIZE] = bytes.try_into().ok()?;
        Some(Self {
            volume_id: VolumeId(u32::from_le_bytes([arr[0], arr[1], arr[2], arr[3]])),
            resume_usn: u64::from_le_bytes([
                arr[4], arr[5], arr[6], arr[7], arr[8], arr[9], arr[10], arr[11],
            ]),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsnJournalOpenedPayload {
    pub volume_id: VolumeId,
    pub journal_id: JournalId,
    pub current_usn: u64,
}

impl UsnJournalOpenedPayload {
    pub const WIRE_SIZE: usize = 20;

    #[must_use]
    pub const fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        let v = self.volume_id.0.to_le_bytes();
        let j = self.journal_id.0.to_le_bytes();
        let u = self.current_usn.to_le_bytes();
        [
            v[0], v[1], v[2], v[3], j[0], j[1], j[2], j[3], j[4], j[5], j[6], j[7], u[0], u[1],
            u[2], u[3], u[4], u[5], u[6], u[7],
        ]
    }

    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let arr: [u8; Self::WIRE_SIZE] = bytes.try_into().ok()?;
        Some(Self {
            volume_id: VolumeId(u32::from_le_bytes([arr[0], arr[1], arr[2], arr[3]])),
            journal_id: JournalId(u64::from_le_bytes([
                arr[4], arr[5], arr[6], arr[7], arr[8], arr[9], arr[10], arr[11],
            ])),
            current_usn: u64::from_le_bytes([
                arr[12], arr[13], arr[14], arr[15], arr[16], arr[17], arr[18], arr[19],
            ]),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanRecordBatchHeader {
    pub volume_id: VolumeId,
    pub record_count: u32,
    pub resume_cursor_len: u16,
}

impl ScanRecordBatchHeader {
    pub const WIRE_SIZE: usize = 10;

    #[must_use]
    pub const fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        let v = self.volume_id.0.to_le_bytes();
        let c = self.record_count.to_le_bytes();
        let l = self.resume_cursor_len.to_le_bytes();
        [v[0], v[1], v[2], v[3], c[0], c[1], c[2], c[3], l[0], l[1]]
    }

    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let arr: [u8; Self::WIRE_SIZE] = bytes.try_into().ok()?;
        Some(Self {
            volume_id: VolumeId(u32::from_le_bytes([arr[0], arr[1], arr[2], arr[3]])),
            record_count: u32::from_le_bytes([arr[4], arr[5], arr[6], arr[7]]),
            resume_cursor_len: u16::from_le_bytes([arr[8], arr[9]]),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanRecordBatchV2Header {
    pub volume_id: VolumeId,
    pub record_count: u32,
    pub resume_cursor_len: u16,
    pub record_format_version: u16,
}

impl ScanRecordBatchV2Header {
    pub const WIRE_SIZE: usize = 12;

    #[must_use]
    pub const fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        let v = self.volume_id.0.to_le_bytes();
        let c = self.record_count.to_le_bytes();
        let l = self.resume_cursor_len.to_le_bytes();
        let r = self.record_format_version.to_le_bytes();
        [
            v[0], v[1], v[2], v[3], c[0], c[1], c[2], c[3], l[0], l[1], r[0], r[1],
        ]
    }

    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let arr: [u8; Self::WIRE_SIZE] = bytes.try_into().ok()?;
        Some(Self {
            volume_id: VolumeId(u32::from_le_bytes([arr[0], arr[1], arr[2], arr[3]])),
            record_count: u32::from_le_bytes([arr[4], arr[5], arr[6], arr[7]]),
            resume_cursor_len: u16::from_le_bytes([arr[8], arr[9]]),
            record_format_version: u16::from_le_bytes([arr[10], arr[11]]),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalRecordBatchHeader {
    pub volume_id: VolumeId,
    pub record_count: u32,
    pub latest_usn: u64,
}

impl JournalRecordBatchHeader {
    pub const WIRE_SIZE: usize = 16;

    #[must_use]
    pub const fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        let v = self.volume_id.0.to_le_bytes();
        let c = self.record_count.to_le_bytes();
        let u = self.latest_usn.to_le_bytes();
        [
            v[0], v[1], v[2], v[3], c[0], c[1], c[2], c[3], u[0], u[1], u[2], u[3], u[4], u[5],
            u[6], u[7],
        ]
    }

    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let arr: [u8; Self::WIRE_SIZE] = bytes.try_into().ok()?;
        Some(Self {
            volume_id: VolumeId(u32::from_le_bytes([arr[0], arr[1], arr[2], arr[3]])),
            record_count: u32::from_le_bytes([arr[4], arr[5], arr[6], arr[7]]),
            latest_usn: u64::from_le_bytes([
                arr[8], arr[9], arr[10], arr[11], arr[12], arr[13], arr[14], arr[15],
            ]),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalRecordBatchV2Header {
    pub volume_id: VolumeId,
    pub record_count: u32,
    pub latest_usn: u64,
    pub record_format_version: u16,
}

impl JournalRecordBatchV2Header {
    pub const WIRE_SIZE: usize = 18;

    #[must_use]
    pub const fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        let v = self.volume_id.0.to_le_bytes();
        let c = self.record_count.to_le_bytes();
        let u = self.latest_usn.to_le_bytes();
        let r = self.record_format_version.to_le_bytes();
        [
            v[0], v[1], v[2], v[3], c[0], c[1], c[2], c[3], u[0], u[1], u[2], u[3], u[4], u[5],
            u[6], u[7], r[0], r[1],
        ]
    }

    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let arr: [u8; Self::WIRE_SIZE] = bytes.try_into().ok()?;
        Some(Self {
            volume_id: VolumeId(u32::from_le_bytes([arr[0], arr[1], arr[2], arr[3]])),
            record_count: u32::from_le_bytes([arr[4], arr[5], arr[6], arr[7]]),
            latest_usn: u64::from_le_bytes([
                arr[8], arr[9], arr[10], arr[11], arr[12], arr[13], arr[14], arr[15],
            ]),
            record_format_version: u16::from_le_bytes([arr[16], arr[17]]),
        })
    }
}

pub type JournalRecordBatchV3Header = JournalRecordBatchV2Header;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_message_types_and_validators() {
        assert_eq!(MessageType::from_u16(0), None);
        assert_eq!(MessageType::from_u16(11), None);
        assert_eq!(MessageType::from_u16(24), None);
        assert_eq!(
            MessageType::from_u16(23),
            Some(MessageType::ScanAttemptStarted)
        );

        assert!(is_scan_cursor_length_valid(0));
        assert!(is_scan_cursor_length_valid(K_MAX_SCAN_CURSOR_LENGTH_BYTES));
        assert!(!is_scan_cursor_length_valid(
            K_MAX_SCAN_CURSOR_LENGTH_BYTES + 1
        ));

        assert!(are_start_volume_scan_flags_valid(0));
        assert!(are_start_volume_scan_flags_valid(
            K_START_VOLUME_SCAN_LOW_PRIORITY
        ));
        assert!(!are_start_volume_scan_flags_valid(
            !K_KNOWN_START_VOLUME_SCAN_FLAGS
        ));
    }

    #[test]
    fn wire_payload_round_trips() {
        let vl = VolumeList {
            volumes: vec![
                VolumeInfo {
                    id: VolumeId(1),
                    drive_letter: u16::from(b'C'),
                },
                VolumeInfo {
                    id: VolumeId(2),
                    drive_letter: u16::from(b'D'),
                },
            ],
        };
        let encoded = vl.encode().unwrap();
        assert_eq!(VolumeList::decode(&encoded), Some(vl));
        assert_eq!(VolumeList::decode(&encoded[..encoded.len() - 1]), None);

        let scan = StartVolumeScanRequest {
            volume_id: VolumeId(9),
            flags: K_START_VOLUME_SCAN_LOW_PRIORITY,
            resume_cursor: vec![1, 2, 3, 4],
        };
        let scan_bytes = scan.encode().unwrap();
        assert_eq!(
            StartVolumeScanRequest::decode(&scan_bytes),
            Some(scan.clone())
        );

        let v1_bytes = scan.encode_v1().unwrap();
        let decoded_v1 = StartVolumeScanRequest::decode(&v1_bytes).unwrap();
        assert_eq!(decoded_v1.volume_id, VolumeId(9));
        assert_eq!(decoded_v1.flags, 0);
        assert_eq!(decoded_v1.resume_cursor, vec![1, 2, 3, 4]);

        let opened = UsnJournalOpenedPayload {
            volume_id: VolumeId(7),
            journal_id: JournalId(0x0102_0304_0506_0708),
            current_usn: 999_000,
        };
        assert_eq!(
            UsnJournalOpenedPayload::decode(&opened.to_le_bytes()),
            Some(opened)
        );
    }
}
