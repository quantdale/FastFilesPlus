//! MFT and USN wire record batch parsers, serializers, and compatibility adapters.

use bitflags::bitflags;

/// NTFS `$FILE_NAME` maximum length in UTF-16 code units (`1..=255`).
pub const K_MAX_FILE_NAME_LENGTH_CHARS: u16 = 255;

/// Maximum number of records allowed in a single MFT or USN batch frame.
pub const K_MAX_BATCH_RECORD_COUNT: u32 = 8192;

bitflags! {
    /// Authoritative field-presence mask for USN delta V2/V3 records.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct UsnDeltaFieldMask: u32 {
        const PARENT_ID = 1 << 0;
        const NAME = 1 << 1;
        const SIZE_BYTES = 1 << 2;
        const CREATION_TIME = 1 << 3;
        const LAST_MODIFIED_TIME = 1 << 4;
        const LAST_ACCESS_TIME = 1 << 5;
        const ATTRIBUTES = 1 << 6;
        const ALLOCATED_SIZE_BYTES = 1 << 7;
    }
}

pub const K_USN_FIELD_PARENT_ID: u32 = UsnDeltaFieldMask::PARENT_ID.bits();
pub const K_USN_FIELD_NAME: u32 = UsnDeltaFieldMask::NAME.bits();
pub const K_USN_FIELD_SIZE_BYTES: u32 = UsnDeltaFieldMask::SIZE_BYTES.bits();
pub const K_USN_FIELD_CREATION_TIME: u32 = UsnDeltaFieldMask::CREATION_TIME.bits();
pub const K_USN_FIELD_LAST_MODIFIED_TIME: u32 = UsnDeltaFieldMask::LAST_MODIFIED_TIME.bits();
pub const K_USN_FIELD_LAST_ACCESS_TIME: u32 = UsnDeltaFieldMask::LAST_ACCESS_TIME.bits();
pub const K_USN_FIELD_ATTRIBUTES: u32 = UsnDeltaFieldMask::ATTRIBUTES.bits();
pub const K_USN_FIELD_ALLOCATED_SIZE_BYTES: u32 = UsnDeltaFieldMask::ALLOCATED_SIZE_BYTES.bits();

pub const K_USN_FIELD_MASK_V2: u32 = 0x7F;
pub const K_USN_FIELD_MASK_V3: u32 = 0xFF;
pub const K_USN_FIELD_MASK_ALL: u32 = K_USN_FIELD_MASK_V3;
pub const K_USN_FIELD_MASK_REQUIRED_FOR_V1: u32 = K_USN_FIELD_PARENT_ID
    | K_USN_FIELD_NAME
    | K_USN_FIELD_SIZE_BYTES
    | K_USN_FIELD_LAST_MODIFIED_TIME
    | K_USN_FIELD_ATTRIBUTES;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MftRecordFixedV1 {
    pub file_reference_number: u64,
    pub parent_file_reference_number: u64,
    pub creation_time: u64,
    pub last_modified_time: u64,
    pub last_access_time: u64,
    pub size_bytes: u64,
    pub file_attributes: u32,
    pub file_name_length_chars: u16,
}

impl MftRecordFixedV1 {
    pub const WIRE_SIZE: usize = 54;

    #[must_use]
    pub fn from_le_bytes(bytes: [u8; Self::WIRE_SIZE]) -> Self {
        Self {
            file_reference_number: u64::from_le_bytes(bytes[0..8].try_into().unwrap_or([0; 8])),
            parent_file_reference_number: u64::from_le_bytes(
                bytes[8..16].try_into().unwrap_or([0; 8]),
            ),
            creation_time: u64::from_le_bytes(bytes[16..24].try_into().unwrap_or([0; 8])),
            last_modified_time: u64::from_le_bytes(bytes[24..32].try_into().unwrap_or([0; 8])),
            last_access_time: u64::from_le_bytes(bytes[32..40].try_into().unwrap_or([0; 8])),
            size_bytes: u64::from_le_bytes(bytes[40..48].try_into().unwrap_or([0; 8])),
            file_attributes: u32::from_le_bytes(bytes[48..52].try_into().unwrap_or([0; 4])),
            file_name_length_chars: u16::from_le_bytes([bytes[52], bytes[53]]),
        }
    }

    #[must_use]
    pub fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        let mut out = [0u8; Self::WIRE_SIZE];
        out[0..8].copy_from_slice(&self.file_reference_number.to_le_bytes());
        out[8..16].copy_from_slice(&self.parent_file_reference_number.to_le_bytes());
        out[16..24].copy_from_slice(&self.creation_time.to_le_bytes());
        out[24..32].copy_from_slice(&self.last_modified_time.to_le_bytes());
        out[32..40].copy_from_slice(&self.last_access_time.to_le_bytes());
        out[40..48].copy_from_slice(&self.size_bytes.to_le_bytes());
        out[48..52].copy_from_slice(&self.file_attributes.to_le_bytes());
        out[52..54].copy_from_slice(&self.file_name_length_chars.to_le_bytes());
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MftRecordFixedV2 {
    pub file_reference_number: u64,
    pub parent_file_reference_number: u64,
    pub creation_time: u64,
    pub last_modified_time: u64,
    pub last_access_time: u64,
    pub size_bytes: u64,
    pub allocated_size_bytes: u64,
    pub file_attributes: u32,
    pub file_name_length_chars: u16,
}

impl MftRecordFixedV2 {
    pub const WIRE_SIZE: usize = 62;

    #[must_use]
    pub fn from_le_bytes(bytes: [u8; Self::WIRE_SIZE]) -> Self {
        Self {
            file_reference_number: u64::from_le_bytes(bytes[0..8].try_into().unwrap_or([0; 8])),
            parent_file_reference_number: u64::from_le_bytes(
                bytes[8..16].try_into().unwrap_or([0; 8]),
            ),
            creation_time: u64::from_le_bytes(bytes[16..24].try_into().unwrap_or([0; 8])),
            last_modified_time: u64::from_le_bytes(bytes[24..32].try_into().unwrap_or([0; 8])),
            last_access_time: u64::from_le_bytes(bytes[32..40].try_into().unwrap_or([0; 8])),
            size_bytes: u64::from_le_bytes(bytes[40..48].try_into().unwrap_or([0; 8])),
            allocated_size_bytes: u64::from_le_bytes(bytes[48..56].try_into().unwrap_or([0; 8])),
            file_attributes: u32::from_le_bytes(bytes[56..60].try_into().unwrap_or([0; 4])),
            file_name_length_chars: u16::from_le_bytes([bytes[60], bytes[61]]),
        }
    }

    #[must_use]
    pub fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        let mut out = [0u8; Self::WIRE_SIZE];
        out[0..8].copy_from_slice(&self.file_reference_number.to_le_bytes());
        out[8..16].copy_from_slice(&self.parent_file_reference_number.to_le_bytes());
        out[16..24].copy_from_slice(&self.creation_time.to_le_bytes());
        out[24..32].copy_from_slice(&self.last_modified_time.to_le_bytes());
        out[32..40].copy_from_slice(&self.last_access_time.to_le_bytes());
        out[40..48].copy_from_slice(&self.size_bytes.to_le_bytes());
        out[48..56].copy_from_slice(&self.allocated_size_bytes.to_le_bytes());
        out[56..60].copy_from_slice(&self.file_attributes.to_le_bytes());
        out[60..62].copy_from_slice(&self.file_name_length_chars.to_le_bytes());
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UsnDeltaFixedV1 {
    pub usn: u64,
    pub file_reference_number: u64,
    pub parent_file_reference_number: u64,
    pub reason: u32,
    pub timestamp: u64,
    pub size_bytes: u64,
    pub file_attributes: u32,
    pub file_name_length_chars: u16,
}

impl UsnDeltaFixedV1 {
    pub const WIRE_SIZE: usize = 50;

    #[must_use]
    pub fn from_le_bytes(bytes: [u8; Self::WIRE_SIZE]) -> Self {
        Self {
            usn: u64::from_le_bytes(bytes[0..8].try_into().unwrap_or([0; 8])),
            file_reference_number: u64::from_le_bytes(bytes[8..16].try_into().unwrap_or([0; 8])),
            parent_file_reference_number: u64::from_le_bytes(
                bytes[16..24].try_into().unwrap_or([0; 8]),
            ),
            reason: u32::from_le_bytes(bytes[24..28].try_into().unwrap_or([0; 4])),
            timestamp: u64::from_le_bytes(bytes[28..36].try_into().unwrap_or([0; 8])),
            size_bytes: u64::from_le_bytes(bytes[36..44].try_into().unwrap_or([0; 8])),
            file_attributes: u32::from_le_bytes(bytes[44..48].try_into().unwrap_or([0; 4])),
            file_name_length_chars: u16::from_le_bytes([bytes[48], bytes[49]]),
        }
    }

    #[must_use]
    pub fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        let mut out = [0u8; Self::WIRE_SIZE];
        out[0..8].copy_from_slice(&self.usn.to_le_bytes());
        out[8..16].copy_from_slice(&self.file_reference_number.to_le_bytes());
        out[16..24].copy_from_slice(&self.parent_file_reference_number.to_le_bytes());
        out[24..28].copy_from_slice(&self.reason.to_le_bytes());
        out[28..36].copy_from_slice(&self.timestamp.to_le_bytes());
        out[36..44].copy_from_slice(&self.size_bytes.to_le_bytes());
        out[44..48].copy_from_slice(&self.file_attributes.to_le_bytes());
        out[48..50].copy_from_slice(&self.file_name_length_chars.to_le_bytes());
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UsnDeltaFixedV2 {
    pub usn: u64,
    pub file_reference_number: u64,
    pub parent_file_reference_number: u64,
    pub reason: u32,
    pub timestamp: u64,
    pub creation_time: u64,
    pub last_modified_time: u64,
    pub last_access_time: u64,
    pub size_bytes: u64,
    pub file_attributes: u32,
    pub field_mask: u32,
    pub file_name_length_chars: u16,
}

impl UsnDeltaFixedV2 {
    pub const WIRE_SIZE: usize = 78;

    #[must_use]
    pub fn from_le_bytes(bytes: [u8; Self::WIRE_SIZE]) -> Self {
        Self {
            usn: u64::from_le_bytes(bytes[0..8].try_into().unwrap_or([0; 8])),
            file_reference_number: u64::from_le_bytes(bytes[8..16].try_into().unwrap_or([0; 8])),
            parent_file_reference_number: u64::from_le_bytes(
                bytes[16..24].try_into().unwrap_or([0; 8]),
            ),
            reason: u32::from_le_bytes(bytes[24..28].try_into().unwrap_or([0; 4])),
            timestamp: u64::from_le_bytes(bytes[28..36].try_into().unwrap_or([0; 8])),
            creation_time: u64::from_le_bytes(bytes[36..44].try_into().unwrap_or([0; 8])),
            last_modified_time: u64::from_le_bytes(bytes[44..52].try_into().unwrap_or([0; 8])),
            last_access_time: u64::from_le_bytes(bytes[52..60].try_into().unwrap_or([0; 8])),
            size_bytes: u64::from_le_bytes(bytes[60..68].try_into().unwrap_or([0; 8])),
            file_attributes: u32::from_le_bytes(bytes[68..72].try_into().unwrap_or([0; 4])),
            field_mask: u32::from_le_bytes(bytes[72..76].try_into().unwrap_or([0; 4])),
            file_name_length_chars: u16::from_le_bytes([bytes[76], bytes[77]]),
        }
    }

    #[must_use]
    pub fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        let mut out = [0u8; Self::WIRE_SIZE];
        out[0..8].copy_from_slice(&self.usn.to_le_bytes());
        out[8..16].copy_from_slice(&self.file_reference_number.to_le_bytes());
        out[16..24].copy_from_slice(&self.parent_file_reference_number.to_le_bytes());
        out[24..28].copy_from_slice(&self.reason.to_le_bytes());
        out[28..36].copy_from_slice(&self.timestamp.to_le_bytes());
        out[36..44].copy_from_slice(&self.creation_time.to_le_bytes());
        out[44..52].copy_from_slice(&self.last_modified_time.to_le_bytes());
        out[52..60].copy_from_slice(&self.last_access_time.to_le_bytes());
        out[60..68].copy_from_slice(&self.size_bytes.to_le_bytes());
        out[68..72].copy_from_slice(&self.file_attributes.to_le_bytes());
        out[72..76].copy_from_slice(&self.field_mask.to_le_bytes());
        out[76..78].copy_from_slice(&self.file_name_length_chars.to_le_bytes());
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UsnDeltaFixedV3 {
    pub usn: u64,
    pub file_reference_number: u64,
    pub parent_file_reference_number: u64,
    pub reason: u32,
    pub timestamp: u64,
    pub creation_time: u64,
    pub last_modified_time: u64,
    pub last_access_time: u64,
    pub size_bytes: u64,
    pub allocated_size_bytes: u64,
    pub file_attributes: u32,
    pub field_mask: u32,
    pub file_name_length_chars: u16,
}

impl UsnDeltaFixedV3 {
    pub const WIRE_SIZE: usize = 86;

    #[must_use]
    pub fn from_le_bytes(bytes: [u8; Self::WIRE_SIZE]) -> Self {
        Self {
            usn: u64::from_le_bytes(bytes[0..8].try_into().unwrap_or([0; 8])),
            file_reference_number: u64::from_le_bytes(bytes[8..16].try_into().unwrap_or([0; 8])),
            parent_file_reference_number: u64::from_le_bytes(
                bytes[16..24].try_into().unwrap_or([0; 8]),
            ),
            reason: u32::from_le_bytes(bytes[24..28].try_into().unwrap_or([0; 4])),
            timestamp: u64::from_le_bytes(bytes[28..36].try_into().unwrap_or([0; 8])),
            creation_time: u64::from_le_bytes(bytes[36..44].try_into().unwrap_or([0; 8])),
            last_modified_time: u64::from_le_bytes(bytes[44..52].try_into().unwrap_or([0; 8])),
            last_access_time: u64::from_le_bytes(bytes[52..60].try_into().unwrap_or([0; 8])),
            size_bytes: u64::from_le_bytes(bytes[60..68].try_into().unwrap_or([0; 8])),
            allocated_size_bytes: u64::from_le_bytes(bytes[68..76].try_into().unwrap_or([0; 8])),
            file_attributes: u32::from_le_bytes(bytes[76..80].try_into().unwrap_or([0; 4])),
            field_mask: u32::from_le_bytes(bytes[80..84].try_into().unwrap_or([0; 4])),
            file_name_length_chars: u16::from_le_bytes([bytes[84], bytes[85]]),
        }
    }

    #[must_use]
    pub fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        let mut out = [0u8; Self::WIRE_SIZE];
        out[0..8].copy_from_slice(&self.usn.to_le_bytes());
        out[8..16].copy_from_slice(&self.file_reference_number.to_le_bytes());
        out[16..24].copy_from_slice(&self.parent_file_reference_number.to_le_bytes());
        out[24..28].copy_from_slice(&self.reason.to_le_bytes());
        out[28..36].copy_from_slice(&self.timestamp.to_le_bytes());
        out[36..44].copy_from_slice(&self.creation_time.to_le_bytes());
        out[44..52].copy_from_slice(&self.last_modified_time.to_le_bytes());
        out[52..60].copy_from_slice(&self.last_access_time.to_le_bytes());
        out[60..68].copy_from_slice(&self.size_bytes.to_le_bytes());
        out[68..76].copy_from_slice(&self.allocated_size_bytes.to_le_bytes());
        out[76..80].copy_from_slice(&self.file_attributes.to_le_bytes());
        out[80..84].copy_from_slice(&self.field_mask.to_le_bytes());
        out[84..86].copy_from_slice(&self.file_name_length_chars.to_le_bytes());
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MftRecordV1 {
    pub fixed: MftRecordFixedV1,
    pub file_name: Vec<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MftRecordV2 {
    pub fixed: MftRecordFixedV2,
    pub file_name: Vec<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UsnDeltaV1 {
    pub fixed: UsnDeltaFixedV1,
    pub file_name: Vec<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UsnDeltaV2 {
    pub fixed: UsnDeltaFixedV2,
    pub file_name: Vec<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UsnDeltaV3 {
    pub fixed: UsnDeltaFixedV3,
    pub file_name: Vec<u16>,
}

#[must_use]
pub const fn is_file_name_length_valid(length_chars: u16) -> bool {
    length_chars >= 1 && length_chars <= K_MAX_FILE_NAME_LENGTH_CHARS
}

#[must_use]
pub const fn is_batch_count_plausible(
    declared_count: u32,
    payload_size: usize,
    fixed_record_size: usize,
) -> bool {
    if declared_count > K_MAX_BATCH_RECORD_COUNT {
        return false;
    }
    let Some(min_per_record) = (fixed_record_size as u64).checked_add(2) else {
        return false;
    };
    let Some(min_possible_size) = (declared_count as u64).checked_mul(min_per_record) else {
        return false;
    };
    min_possible_size <= payload_size as u64
}

fn parse_batch_generic<F, R, const N: usize>(
    payload: &[u8],
    declared_count: u32,
    decode_fixed: impl Fn([u8; N]) -> F,
    name_len_of: impl Fn(&F) -> u16,
    build_record: impl Fn(F, Vec<u16>) -> Option<R>,
) -> Option<Vec<R>> {
    if !is_batch_count_plausible(declared_count, payload.len(), N) {
        return None;
    }

    let mut records = Vec::new();
    records.try_reserve_exact(declared_count as usize).ok()?;

    let mut offset = 0usize;
    for _ in 0..declared_count {
        let fixed_end = offset.checked_add(N)?;
        let fixed_slice = payload.get(offset..fixed_end)?;
        let fixed_arr: [u8; N] = fixed_slice.try_into().ok()?;
        let fixed = decode_fixed(fixed_arr);

        let name_len = name_len_of(&fixed);
        if !is_file_name_length_valid(name_len) {
            return None;
        }
        let name_bytes_len = (name_len as usize).checked_mul(2)?;
        let name_end = fixed_end.checked_add(name_bytes_len)?;
        let name_bytes = payload.get(fixed_end..name_end)?;

        let mut file_name = Vec::with_capacity(name_len as usize);
        file_name.extend(
            name_bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&chunk| u16::from_le_bytes(chunk)),
        );

        records.push(build_record(fixed, file_name)?);
        offset = name_end;
    }

    if offset != payload.len() {
        return None;
    }

    Some(records)
}

#[must_use]
pub fn parse_mft_batch(payload: &[u8], declared_count: u32) -> Option<Vec<MftRecordV1>> {
    parse_batch_generic(
        payload,
        declared_count,
        MftRecordFixedV1::from_le_bytes,
        |f| f.file_name_length_chars,
        |fixed, file_name| Some(MftRecordV1 { fixed, file_name }),
    )
}

#[must_use]
pub fn parse_mft_batch_v2(payload: &[u8], declared_count: u32) -> Option<Vec<MftRecordV2>> {
    parse_batch_generic(
        payload,
        declared_count,
        MftRecordFixedV2::from_le_bytes,
        |f| f.file_name_length_chars,
        |fixed, file_name| Some(MftRecordV2 { fixed, file_name }),
    )
}

#[must_use]
pub fn parse_usn_delta_batch(payload: &[u8], declared_count: u32) -> Option<Vec<UsnDeltaV1>> {
    parse_batch_generic(
        payload,
        declared_count,
        UsnDeltaFixedV1::from_le_bytes,
        |f| f.file_name_length_chars,
        |fixed, file_name| Some(UsnDeltaV1 { fixed, file_name }),
    )
}

#[must_use]
pub fn parse_usn_delta_v2_batch(payload: &[u8], declared_count: u32) -> Option<Vec<UsnDeltaV2>> {
    parse_batch_generic(
        payload,
        declared_count,
        UsnDeltaFixedV2::from_le_bytes,
        |f| f.file_name_length_chars,
        |fixed, file_name| {
            if (fixed.field_mask & !K_USN_FIELD_MASK_V2) != 0 {
                return None;
            }
            Some(UsnDeltaV2 { fixed, file_name })
        },
    )
}

#[must_use]
pub fn parse_usn_delta_v3_batch(payload: &[u8], declared_count: u32) -> Option<Vec<UsnDeltaV3>> {
    parse_batch_generic(
        payload,
        declared_count,
        UsnDeltaFixedV3::from_le_bytes,
        |f| f.file_name_length_chars,
        |fixed, file_name| {
            if (fixed.field_mask & !K_USN_FIELD_MASK_ALL) != 0 {
                return None;
            }
            if (fixed.field_mask & K_USN_FIELD_ALLOCATED_SIZE_BYTES) == 0
                && fixed.allocated_size_bytes != 0
            {
                return None;
            }
            Some(UsnDeltaV3 { fixed, file_name })
        },
    )
}

#[must_use]
pub fn upgrade_usn_delta_v1(record: &UsnDeltaV1) -> UsnDeltaV2 {
    UsnDeltaV2 {
        fixed: UsnDeltaFixedV2 {
            usn: record.fixed.usn,
            file_reference_number: record.fixed.file_reference_number,
            parent_file_reference_number: record.fixed.parent_file_reference_number,
            reason: record.fixed.reason,
            timestamp: record.fixed.timestamp,
            creation_time: 0,
            last_modified_time: record.fixed.timestamp,
            last_access_time: 0,
            size_bytes: record.fixed.size_bytes,
            file_attributes: record.fixed.file_attributes,
            field_mask: K_USN_FIELD_MASK_REQUIRED_FOR_V1,
            file_name_length_chars: record.fixed.file_name_length_chars,
        },
        file_name: record.file_name.clone(),
    }
}

#[must_use]
pub fn upgrade_usn_delta_v2(record: &UsnDeltaV2) -> UsnDeltaV3 {
    UsnDeltaV3 {
        fixed: UsnDeltaFixedV3 {
            usn: record.fixed.usn,
            file_reference_number: record.fixed.file_reference_number,
            parent_file_reference_number: record.fixed.parent_file_reference_number,
            reason: record.fixed.reason,
            timestamp: record.fixed.timestamp,
            creation_time: record.fixed.creation_time,
            last_modified_time: record.fixed.last_modified_time,
            last_access_time: record.fixed.last_access_time,
            size_bytes: record.fixed.size_bytes,
            allocated_size_bytes: 0,
            file_attributes: record.fixed.file_attributes,
            field_mask: record.fixed.field_mask & K_USN_FIELD_MASK_V2,
            file_name_length_chars: record.fixed.file_name_length_chars,
        },
        file_name: record.file_name.clone(),
    }
}

#[must_use]
pub fn downgrade_usn_delta_v2(record: &UsnDeltaV2) -> UsnDeltaV1 {
    UsnDeltaV1 {
        fixed: UsnDeltaFixedV1 {
            usn: record.fixed.usn,
            file_reference_number: record.fixed.file_reference_number,
            parent_file_reference_number: record.fixed.parent_file_reference_number,
            reason: record.fixed.reason,
            timestamp: record.fixed.timestamp,
            size_bytes: record.fixed.size_bytes,
            file_attributes: record.fixed.file_attributes,
            file_name_length_chars: record.fixed.file_name_length_chars,
        },
        file_name: record.file_name.clone(),
    }
}

#[must_use]
pub const fn is_representable_in_usn_v2(record: &UsnDeltaV3) -> bool {
    if (record.fixed.field_mask & !K_USN_FIELD_MASK_ALL) != 0 {
        return false;
    }
    (record.fixed.field_mask & K_USN_FIELD_ALLOCATED_SIZE_BYTES) == 0
}

#[must_use]
pub fn downgrade_usn_delta_v3(record: &UsnDeltaV3) -> UsnDeltaV2 {
    UsnDeltaV2 {
        fixed: UsnDeltaFixedV2 {
            usn: record.fixed.usn,
            file_reference_number: record.fixed.file_reference_number,
            parent_file_reference_number: record.fixed.parent_file_reference_number,
            reason: record.fixed.reason,
            timestamp: record.fixed.timestamp,
            creation_time: record.fixed.creation_time,
            last_modified_time: record.fixed.last_modified_time,
            last_access_time: record.fixed.last_access_time,
            size_bytes: record.fixed.size_bytes,
            file_attributes: record.fixed.file_attributes,
            field_mask: record.fixed.field_mask & K_USN_FIELD_MASK_V2,
            file_name_length_chars: record.fixed.file_name_length_chars,
        },
        file_name: record.file_name.clone(),
    }
}

#[must_use]
pub fn downgrade_usn_delta_v3_to_v1(record: &UsnDeltaV3) -> UsnDeltaV1 {
    UsnDeltaV1 {
        fixed: UsnDeltaFixedV1 {
            usn: record.fixed.usn,
            file_reference_number: record.fixed.file_reference_number,
            parent_file_reference_number: record.fixed.parent_file_reference_number,
            reason: record.fixed.reason,
            timestamp: record.fixed.timestamp,
            size_bytes: record.fixed.size_bytes,
            file_attributes: record.fixed.file_attributes,
            file_name_length_chars: record.fixed.file_name_length_chars,
        },
        file_name: record.file_name.clone(),
    }
}

fn serialize_batch_generic<R, const N: usize>(
    records: &[R],
    name_len_of: impl Fn(&R) -> u16,
    file_name_of: impl Fn(&R) -> &[u16],
    encode_fixed: impl Fn(&R) -> [u8; N],
) -> (Vec<u8>, u32) {
    let mut total = 0usize;
    let mut count = 0u32;
    for r in records {
        let len_chars = name_len_of(r);
        let name = file_name_of(r);
        if !is_file_name_length_valid(len_chars) || usize::from(len_chars) != name.len() {
            continue;
        }
        total = total.saturating_add(N + name.len() * 2);
        count = count.saturating_add(1);
    }

    let mut out = Vec::with_capacity(total);
    let mut name_scratch = [0u8; (K_MAX_FILE_NAME_LENGTH_CHARS as usize) * 2];
    for r in records {
        let len_chars = name_len_of(r);
        let name = file_name_of(r);
        if !is_file_name_length_valid(len_chars) || usize::from(len_chars) != name.len() {
            continue;
        }
        out.extend_from_slice(&encode_fixed(r));
        let dst = &mut name_scratch[..name.len() * 2];
        for (chunk, &unit) in dst.as_chunks_mut::<2>().0.iter_mut().zip(name) {
            *chunk = unit.to_le_bytes();
        }
        out.extend_from_slice(dst);
    }
    (out, count)
}

#[must_use]
pub fn serialize_mft_batch(records: &[MftRecordV1]) -> (Vec<u8>, u32) {
    serialize_batch_generic(
        records,
        |r| r.fixed.file_name_length_chars,
        |r| &r.file_name,
        |r| r.fixed.to_le_bytes(),
    )
}

#[must_use]
pub fn serialize_mft_batch_v2(records: &[MftRecordV2]) -> (Vec<u8>, u32) {
    serialize_batch_generic(
        records,
        |r| r.fixed.file_name_length_chars,
        |r| &r.file_name,
        |r| r.fixed.to_le_bytes(),
    )
}

#[must_use]
pub fn serialize_usn_delta_batch(records: &[UsnDeltaV1]) -> (Vec<u8>, u32) {
    serialize_batch_generic(
        records,
        |r| r.fixed.file_name_length_chars,
        |r| &r.file_name,
        |r| r.fixed.to_le_bytes(),
    )
}

#[must_use]
pub fn serialize_usn_delta_v2_batch(records: &[UsnDeltaV2]) -> (Vec<u8>, u32) {
    serialize_batch_generic(
        records,
        |r| r.fixed.file_name_length_chars,
        |r| &r.file_name,
        |r| r.fixed.to_le_bytes(),
    )
}

#[must_use]
pub fn serialize_usn_delta_v3_batch(records: &[UsnDeltaV3]) -> (Vec<u8>, u32) {
    serialize_batch_generic(
        records,
        |r| r.fixed.file_name_length_chars,
        |r| &r.file_name,
        |r| {
            let mut fixed = r.fixed;
            if (fixed.field_mask & K_USN_FIELD_ALLOCATED_SIZE_BYTES) == 0 {
                fixed.allocated_size_bytes = 0;
            }
            fixed.to_le_bytes()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_sizes_match_contract() {
        assert_eq!(MftRecordFixedV1::WIRE_SIZE, 54);
        assert_eq!(MftRecordFixedV2::WIRE_SIZE, 62);
        assert_eq!(UsnDeltaFixedV1::WIRE_SIZE, 50);
        assert_eq!(UsnDeltaFixedV2::WIRE_SIZE, 78);
        assert_eq!(UsnDeltaFixedV3::WIRE_SIZE, 86);
    }

    #[test]
    fn mft_v2_round_trip_and_invalid_drop() {
        let name1: Vec<u16> = "report-\u{00E9}.txt".encode_utf16().collect();
        let valid = MftRecordV2 {
            fixed: MftRecordFixedV2 {
                file_reference_number: 42,
                parent_file_reference_number: 5,
                creation_time: 100,
                last_modified_time: 200,
                last_access_time: 300,
                size_bytes: 12345,
                allocated_size_bytes: 16384,
                file_attributes: 0x20,
                file_name_length_chars: name1.len() as u16,
            },
            file_name: name1.clone(),
        };
        let max_len = MftRecordV2 {
            fixed: MftRecordFixedV2 {
                file_reference_number: 43,
                parent_file_reference_number: 5,
                allocated_size_bytes: 0,
                file_name_length_chars: K_MAX_FILE_NAME_LENGTH_CHARS,
                ..Default::default()
            },
            file_name: vec![u16::from(b'a'); K_MAX_FILE_NAME_LENGTH_CHARS as usize],
        };
        let invalid_empty = MftRecordV2 {
            fixed: MftRecordFixedV2 {
                file_reference_number: 44,
                file_name_length_chars: 0,
                ..Default::default()
            },
            file_name: Vec::new(),
        };
        let invalid_mismatch = MftRecordV2 {
            fixed: MftRecordFixedV2 {
                file_reference_number: 45,
                file_name_length_chars: 4,
                ..Default::default()
            },
            file_name: "abc".encode_utf16().collect(),
        };

        let (bytes, count) =
            serialize_mft_batch_v2(&[valid.clone(), invalid_empty, max_len, invalid_mismatch]);
        assert_eq!(count, 2);

        let parsed = parse_mft_batch_v2(&bytes, count).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].fixed.file_reference_number, 42);
        assert_eq!(parsed[0].fixed.allocated_size_bytes, 16384);
        assert_eq!(parsed[0].file_name, name1);
        assert_eq!(parsed[1].fixed.file_reference_number, 43);
        assert_eq!(parsed[1].fixed.allocated_size_bytes, 0);
        assert_eq!(
            parsed[1].file_name.len(),
            K_MAX_FILE_NAME_LENGTH_CHARS as usize
        );
    }

    #[test]
    fn reject_malformed_batches_fail_closed() {
        assert!(!is_file_name_length_valid(0));
        assert!(is_file_name_length_valid(1));
        assert!(is_file_name_length_valid(K_MAX_FILE_NAME_LENGTH_CHARS));
        assert!(!is_file_name_length_valid(K_MAX_FILE_NAME_LENGTH_CHARS + 1));

        assert!(!is_batch_count_plausible(
            K_MAX_BATCH_RECORD_COUNT + 1,
            1024 * 1024,
            MftRecordFixedV1::WIRE_SIZE
        ));
        assert!(!is_batch_count_plausible(
            10,
            MftRecordFixedV1::WIRE_SIZE,
            MftRecordFixedV1::WIRE_SIZE
        ));
        assert!(!is_batch_count_plausible(
            u32::MAX,
            64,
            MftRecordFixedV1::WIRE_SIZE
        ));

        let name: Vec<u16> = "ok.bin".encode_utf16().collect();
        let rec = MftRecordV1 {
            fixed: MftRecordFixedV1 {
                file_reference_number: 7,
                file_name_length_chars: name.len() as u16,
                ..Default::default()
            },
            file_name: name,
        };
        let (good, count) = serialize_mft_batch(std::slice::from_ref(&rec));
        assert_eq!(count, 1);

        assert!(parse_mft_batch(&good[..good.len() - 1], 1).is_none());

        let mut trailing = good.clone();
        trailing.push(0xAA);
        assert!(parse_mft_batch(&trailing, 1).is_none());

        // Length 256 with matching padding bytes must still fail closed.
        let mut bad_fixed = rec.fixed;
        bad_fixed.file_name_length_chars = K_MAX_FILE_NAME_LENGTH_CHARS + 1;
        let mut bad_buf = Vec::new();
        bad_buf.extend_from_slice(&bad_fixed.to_le_bytes());
        bad_buf.resize(
            MftRecordFixedV1::WIRE_SIZE + usize::from(bad_fixed.file_name_length_chars) * 2,
            0x41,
        );
        assert!(parse_mft_batch(&bad_buf, 1).is_none());

        // Unknown field mask in V2 and V3 rejected.
        let bad_v2 = UsnDeltaV2 {
            fixed: UsnDeltaFixedV2 {
                usn: 1,
                field_mask: K_USN_FIELD_MASK_V2 | K_USN_FIELD_ALLOCATED_SIZE_BYTES,
                file_name_length_chars: 1,
                ..Default::default()
            },
            file_name: vec![u16::from(b'x')],
        };
        let (bad_v2_bytes, bad_v2_count) = serialize_usn_delta_v2_batch(&[bad_v2]);
        assert!(parse_usn_delta_v2_batch(&bad_v2_bytes, bad_v2_count).is_none());

        let bad_v3 = UsnDeltaV3 {
            fixed: UsnDeltaFixedV3 {
                usn: 2,
                field_mask: K_USN_FIELD_MASK_V3 | (1 << 15),
                file_name_length_chars: 1,
                ..Default::default()
            },
            file_name: vec![u16::from(b'x')],
        };
        let (bad_v3_bytes, bad_v3_count) = serialize_usn_delta_v3_batch(&[bad_v3]);
        assert!(parse_usn_delta_v3_batch(&bad_v3_bytes, bad_v3_count).is_none());

        // Fabricated allocated_size_bytes when flag unset must be rejected on parse.
        let mut fab_fixed = UsnDeltaFixedV3 {
            usn: 3,
            field_mask: K_USN_FIELD_MASK_V2,
            allocated_size_bytes: 4096,
            file_name_length_chars: 1,
            ..Default::default()
        };
        let mut fab_bytes = Vec::new();
        fab_bytes.extend_from_slice(&fab_fixed.to_le_bytes());
        fab_bytes.extend_from_slice(&u16::from(b'x').to_le_bytes());
        assert!(parse_usn_delta_v3_batch(&fab_bytes, 1).is_none());
        fab_fixed.allocated_size_bytes = 0;
        let mut ok_bytes = Vec::new();
        ok_bytes.extend_from_slice(&fab_fixed.to_le_bytes());
        ok_bytes.extend_from_slice(&u16::from(b'x').to_le_bytes());
        assert!(parse_usn_delta_v3_batch(&ok_bytes, 1).is_some());
    }

    #[test]
    fn usn_upgrade_and_downgrade_preserve_absence() {
        let v1 = UsnDeltaV1 {
            fixed: UsnDeltaFixedV1 {
                usn: 900,
                file_reference_number: 10,
                parent_file_reference_number: 5,
                reason: 0x100,
                timestamp: 555,
                size_bytes: 0,
                file_attributes: 0x20,
                file_name_length_chars: 8,
            },
            file_name: "zero.dat".encode_utf16().collect(),
        };

        let v2 = upgrade_usn_delta_v1(&v1);
        assert_eq!(v2.fixed.field_mask, K_USN_FIELD_MASK_REQUIRED_FOR_V1);
        assert_eq!(v2.fixed.field_mask & K_USN_FIELD_CREATION_TIME, 0);
        assert_eq!(v2.fixed.field_mask & K_USN_FIELD_LAST_ACCESS_TIME, 0);

        let v3 = upgrade_usn_delta_v2(&v2);
        assert_eq!(v3.fixed.field_mask & K_USN_FIELD_ALLOCATED_SIZE_BYTES, 0);
        assert!(is_representable_in_usn_v2(&v3));

        let mut v3_with_alloc = v3;
        v3_with_alloc.fixed.field_mask |= K_USN_FIELD_ALLOCATED_SIZE_BYTES;
        v3_with_alloc.fixed.allocated_size_bytes = 4096;
        assert!(!is_representable_in_usn_v2(&v3_with_alloc));

        let downgraded = downgrade_usn_delta_v3(&v3_with_alloc);
        assert_eq!(
            downgraded.fixed.field_mask & K_USN_FIELD_ALLOCATED_SIZE_BYTES,
            0
        );
        assert_eq!(downgraded.fixed.usn, 900);
    }
}
