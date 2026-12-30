//! Pure-Rust parser for raw on-disk NTFS Master File Table (MFT) records.
//!
//! All raw bytes are treated as untrusted input. Only allowlisted metadata from
//! `$STANDARD_INFORMATION`, `$FILE_NAME`, and the fixed attribute header size
//! fields of the unnamed `$DATA` (`0x80`) attribute on base file records is
//! extracted. `$DATA` file content bytes are never read, copied, or forwarded.

/// Fixed NTFS update sequence array (USA) stride in bytes, even on 4Kn volumes.
pub const UPDATE_SEQUENCE_STRIDE: usize = 512;

/// `FILE_RECORD_SEGMENT_IN_USE` flag in `FILE_RECORD_SEGMENT_HEADER.Flags`.
pub const FILE_RECORD_IN_USE_FLAG: u16 = 0x0001;

/// `FILE_FILE_NAME_INDEX_PRESENT` (directory) flag in `FILE_RECORD_SEGMENT_HEADER.Flags`.
pub const FILE_RECORD_DIRECTORY_FLAG: u16 = 0x0002;

/// Win32 `FILE_ATTRIBUTE_DIRECTORY` bit merged from the MFT record header.
pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;

/// NTFS never lets an `$ATTRIBUTE_LIST` grow beyond this.
const MAX_ATTRIBUTE_LIST_BYTES: usize = 256 * 1024;

/// Most further records read for a file's name. One or two are enough unless the file has a great
/// many hard links or the list is damaged. The record with its size comes on top.
const MAX_NAME_RECORDS_READ: usize = 15;

/// Maximum number of `$MFT` `$DATA` extents accepted before failing closed.
pub const MAX_MFT_DATA_RUN_EXTENTS: usize = 65_536;

const OFFSET_SIGNATURE: usize = 0;
const OFFSET_UPDATE_SEQ_ARRAY_OFFSET: usize = 4;
const OFFSET_UPDATE_SEQ_ARRAY_SIZE: usize = 6;
const OFFSET_FIRST_ATTRIBUTE_OFFSET: usize = 20;
const OFFSET_FLAGS: usize = 22;
const OFFSET_BYTES_IN_USE: usize = 24;
const OFFSET_BASE_FILE_RECORD_SEGMENT: usize = 32;
const MINIMUM_MFT_RECORD_HEADER_SIZE: usize = 48;

const MFT_SEGMENT_NUMBER_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

const ATTR_TYPE_STANDARD_INFORMATION: u32 = 0x10;
const ATTR_TYPE_ATTRIBUTE_LIST: u32 = 0x20;
const ATTR_TYPE_FILE_NAME: u32 = 0x30;
const ATTR_TYPE_DATA: u32 = 0x80;
const ATTR_TYPE_END: u32 = 0xFFFF_FFFF;

const ATTR_FLAG_COMPRESSED: u16 = 0x0001;
const ATTR_FLAG_SPARSE: u16 = 0x8000;

const FILE_NAME_NAMESPACE_DOS: u8 = 2;

/// Result of applying the NTFS Update Sequence Array (USA) fixup and validating
/// the MFT record header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixupResult {
    /// Fixup succeeded (or was already restored) and the record is in use.
    Ok,
    /// Missing `"FILE"` signature.
    NotAFileRecord,
    /// `FILE_RECORD_SEGMENT_IN_USE` (`0x0001`) flag is clear.
    NotInUse,
    /// Internally inconsistent lengths, invalid USA header, or torn/corrupt sector tails.
    Malformed,
}

/// Allowlisted metadata extracted from a base MFT file record.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParsedMftRecord {
    /// Optional caller-populated FRN (left `0` by [`parse_mft_attributes`]).
    pub file_reference_number: u64,
    /// Parent directory MFT file reference number from `$FILE_NAME`.
    pub parent_file_reference_number: u64,
    /// Creation timestamp (Windows FILETIME) from `$STANDARD_INFORMATION`.
    pub creation_time: u64,
    /// Last-modified timestamp (Windows FILETIME) from `$STANDARD_INFORMATION`.
    pub last_modified_time: u64,
    /// Last-access timestamp (Windows FILETIME) from `$STANDARD_INFORMATION`.
    pub last_access_time: u64,
    /// Logical file size in bytes (from unnamed `$DATA` header when present on files, else `$FILE_NAME`).
    pub size_bytes: u64,
    /// Allocated/on-disk size in bytes (from unnamed `$DATA` header when present on files, else `$FILE_NAME`).
    pub allocated_size_bytes: u64,
    /// Merged file attributes (`$STANDARD_INFORMATION` + directory flag from record header).
    pub file_attributes: u32,
    /// File name in UTF-16 code units (preserving unpaired surrogates if any).
    pub file_name: Vec<u16>,
}

/// A single contiguous cluster run of `$MFT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MftExtent {
    /// Starting Logical Cluster Number on the volume.
    pub lcn: u64,
    /// Number of contiguous clusters in this run.
    pub cluster_count: u64,
}

/// Decoded non-resident `$DATA` cluster runs for MFT record #0 (`$MFT`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MftDataRuns {
    /// Ordered list of contiguous cluster extents.
    pub extents: Vec<MftExtent>,
    /// Clamped valid data size in bytes (`min(data_size, valid_data_length)` if `valid_data_length != 0`, else `data_size`).
    pub valid_data_size: u64,
}

#[inline(always)]
fn le_u16_unchecked_in_chunk(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

#[inline(always)]
fn le_u32_unchecked_in_chunk(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

#[inline(always)]
fn le_u64_unchecked_in_chunk(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
        bytes[offset + 4],
        bytes[offset + 5],
        bytes[offset + 6],
        bytes[offset + 7],
    ])
}

#[inline]
fn read_u16_le(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

#[inline]
fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

#[inline]
fn read_u64_le(bytes: &[u8], offset: usize) -> Option<u64> {
    let slice = bytes.get(offset..offset.checked_add(8)?)?;
    Some(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

/// Applies the NTFS Update Sequence Array (USA) fixup in place over fixed
/// `512`-byte strides (even on 4Kn volumes where `bytes_per_sector == 4096`)
/// and validates the `"FILE"` signature and in-use flag.
///
/// This function is idempotent on buffers whose sector tails were already
/// restored by the NTFS filesystem driver. Mixed or mismatched sector tails
/// return [`FixupResult::Malformed`].
pub fn apply_fixup_and_validate(record: &mut [u8], bytes_per_sector: u32) -> FixupResult {
    const MIN_HEADER_SIZE: usize = OFFSET_BYTES_IN_USE + 4;
    if bytes_per_sector == 0
        || record.len() < UPDATE_SEQUENCE_STRIDE
        || !record.len().is_multiple_of(UPDATE_SEQUENCE_STRIDE)
    {
        return FixupResult::Malformed;
    }

    let Some(hdr) = record.first_chunk::<MIN_HEADER_SIZE>() else {
        return FixupResult::Malformed;
    };

    if &hdr[OFFSET_SIGNATURE..OFFSET_SIGNATURE + 4] != b"FILE" {
        return FixupResult::NotAFileRecord;
    }

    let flags = le_u16_unchecked_in_chunk(hdr, OFFSET_FLAGS);
    if (flags & FILE_RECORD_IN_USE_FLAG) == 0 {
        return FixupResult::NotInUse;
    }

    let usa_offset = usize::from(le_u16_unchecked_in_chunk(
        hdr,
        OFFSET_UPDATE_SEQ_ARRAY_OFFSET,
    ));
    let usa_size = usize::from(le_u16_unchecked_in_chunk(hdr, OFFSET_UPDATE_SEQ_ARRAY_SIZE));

    // Fast path for the standard 1024-byte (2-sector) NTFS MFT record.
    if record.len() == UPDATE_SEQUENCE_STRIDE * 2 {
        if usa_size != 3
            || usa_offset < MIN_HEADER_SIZE
            || !usa_offset.is_multiple_of(2)
            || usa_offset > UPDATE_SEQUENCE_STRIDE - 8
        {
            return FixupResult::Malformed;
        }
        let Some(usa_slice) = record.get(usa_offset..usa_offset + 6) else {
            return FixupResult::Malformed;
        };
        let Some(&[u0, u1, t0_0, t0_1, t1_0, t1_1]) = usa_slice.first_chunk::<6>() else {
            return FixupResult::Malformed;
        };
        let usn = [u0, u1];
        let true0 = [t0_0, t0_1];
        let true1 = [t1_0, t1_1];
        let tail0 = [
            record[UPDATE_SEQUENCE_STRIDE - 2],
            record[UPDATE_SEQUENCE_STRIDE - 1],
        ];
        let tail1 = [
            record[UPDATE_SEQUENCE_STRIDE * 2 - 2],
            record[UPDATE_SEQUENCE_STRIDE * 2 - 1],
        ];

        if tail0 == usn && tail1 == usn {
            record[UPDATE_SEQUENCE_STRIDE - 2] = t0_0;
            record[UPDATE_SEQUENCE_STRIDE - 1] = t0_1;
            record[UPDATE_SEQUENCE_STRIDE * 2 - 2] = t1_0;
            record[UPDATE_SEQUENCE_STRIDE * 2 - 1] = t1_1;
            return FixupResult::Ok;
        }
        if tail0 == true0 && tail1 == true1 {
            return FixupResult::Ok;
        }
        return FixupResult::Malformed;
    }

    let Some(usa_bytes) = usa_size.checked_mul(2) else {
        return FixupResult::Malformed;
    };
    let Some(usa_end) = usa_offset.checked_add(usa_bytes) else {
        return FixupResult::Malformed;
    };

    if usa_offset < MIN_HEADER_SIZE
        || !usa_offset.is_multiple_of(2)
        || usa_size < 2
        || usa_end > UPDATE_SEQUENCE_STRIDE - 2
    {
        return FixupResult::Malformed;
    }

    let sector_count = record.len() / UPDATE_SEQUENCE_STRIDE;
    if sector_count + 1 != usa_size {
        return FixupResult::Malformed;
    }

    let Some(usn) = read_u16_le(record, usa_offset) else {
        return FixupResult::Malformed;
    };

    let mut protected_on_disk = true;
    let mut already_restored = true;
    for sector in 0..sector_count {
        let tail_offset = (sector + 1) * UPDATE_SEQUENCE_STRIDE - 2;
        let usa_entry_offset = usa_offset + (sector + 1) * 2;
        let Some(tail_val) = read_u16_le(record, tail_offset) else {
            return FixupResult::Malformed;
        };
        let Some(true_val) = read_u16_le(record, usa_entry_offset) else {
            return FixupResult::Malformed;
        };
        protected_on_disk = protected_on_disk && tail_val == usn;
        already_restored = already_restored && tail_val == true_val;
    }

    if !protected_on_disk && !already_restored {
        return FixupResult::Malformed;
    }

    if protected_on_disk {
        for sector in 0..sector_count {
            let tail_offset = (sector + 1) * UPDATE_SEQUENCE_STRIDE - 2;
            let usa_entry_offset = usa_offset + (sector + 1) * 2;
            let b0 = record[usa_entry_offset];
            let b1 = record[usa_entry_offset + 1];
            record[tail_offset] = b0;
            record[tail_offset + 1] = b1;
        }
    }

    FixupResult::Ok
}

#[derive(Clone, Copy)]
struct StandardInformation {
    creation_time: u64,
    last_modified_time: u64,
    last_access_time: u64,
    file_attributes: u32,
}

#[derive(Clone, Copy)]
struct FileName<'a> {
    parent_reference: u64,
    real_size: u64,
    allocated_size: u64,
    namespace: u8,
    utf16_bytes: &'a [u8],
}

/// What one record says about its file.
struct RecordFacts<'a> {
    base_reference: u64,
    is_directory: bool,
    standard_information: Option<StandardInformation>,
    name: Option<FileName<'a>>,
    /// Logical and allocated size of the unnamed `$DATA`.
    data_size: Option<(u64, u64)>,
}

impl RecordFacts<'_> {
    fn needs_name(&self) -> bool {
        self.name
            .is_none_or(|name| name.namespace == FILE_NAME_NAMESPACE_DOS)
    }

    fn needs_data_size(&self) -> bool {
        !self.is_directory && self.data_size.is_none()
    }

    fn into_parsed(self) -> Option<ParsedMftRecord> {
        let standard = self.standard_information?;
        let name = self.name?;
        let file_attributes = standard.file_attributes
            | if self.is_directory {
                FILE_ATTRIBUTE_DIRECTORY
            } else {
                0
            };
        let is_directory = (file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0;
        let (size_bytes, allocated_size_bytes) = match self.data_size {
            Some(sizes) if !is_directory => sizes,
            _ => (name.real_size, name.allocated_size),
        };
        let units = name.utf16_bytes.as_chunks::<2>().0;
        let mut file_name = Vec::with_capacity(units.len());
        file_name.extend(units.iter().map(|&pair| u16::from_le_bytes(pair)));
        Some(ParsedMftRecord {
            file_reference_number: 0,
            parent_file_reference_number: name.parent_reference,
            creation_time: standard.creation_time,
            last_modified_time: standard.last_modified_time,
            last_access_time: standard.last_access_time,
            size_bytes,
            allocated_size_bytes,
            file_attributes,
            file_name,
        })
    }
}

/// Parses allowlisted attributes (`$STANDARD_INFORMATION`, `$FILE_NAME`, and
/// the fixed header size fields of unnamed `$DATA`) from an already fixed-up
/// and validated base MFT record.
///
/// Rejects extension records (`base_file_record_segment != 0`), missing
/// `0xFFFFFFFF` end markers, malformed `$STANDARD_INFORMATION` or `$DATA`
/// headers, and records without a valid `$FILE_NAME`. Never reads or forwards
/// `$DATA` content bytes.
pub fn parse_mft_attributes(record: &[u8]) -> Option<ParsedMftRecord> {
    base_record_facts(record)?.into_parsed()
}

fn base_record_facts(record: &[u8]) -> Option<RecordFacts<'_>> {
    read_record_facts(record).filter(|facts| (facts.base_reference & MFT_SEGMENT_NUMBER_MASK) == 0)
}

/// Where [`parse_mft_file`] reads what a base record only refers to.
pub trait MftSource {
    /// The record with number `segment`, validated by [`apply_fixup_and_validate`], or `None` if it
    /// is not in use or cannot be read.
    fn record(&mut self, segment: u64) -> Option<Vec<u8>>;

    /// The first `length` bytes stored in `extents`.
    fn clusters(&mut self, extents: &[MftExtent], length: usize) -> Option<Vec<u8>>;
}

/// Like [`parse_mft_attributes`], and also finds the name and size of a file whose attributes do not
/// fit into its base record, such as a very fragmented one or one with many hard links.
///
/// `file_reference` is the file's reference number. `source` is only used for such files, and only
/// if the base record lacks something.
pub fn parse_mft_file(
    record: &[u8],
    file_reference: u64,
    total_volume_clusters: u64,
    source: &mut impl MftSource,
) -> Option<ParsedMftRecord> {
    let mut facts = base_record_facts(record)?;
    if !facts.needs_name() && !facts.needs_data_size() {
        return facts.into_parsed();
    }
    let Some(list) = read_attribute_list(record, total_volume_clusters, source) else {
        return facts.into_parsed();
    };

    let base_segment = file_reference & MFT_SEGMENT_NUMBER_MASK;
    let mut wanted: Vec<u64> = Vec::new();
    let mut size_segment = None;
    let mut offset = 0usize;
    while let Some(entry) = list.get(offset..).and_then(<[u8]>::first_chunk::<26>) {
        let entry_length = usize::from(le_u16_unchecked_in_chunk(entry, 4));
        if entry_length < entry.len() {
            break;
        }
        offset += entry_length;
        let is_wanted = match le_u32_unchecked_in_chunk(entry, 0) {
            ATTR_TYPE_FILE_NAME => facts.needs_name() && wanted.len() < MAX_NAME_RECORDS_READ,
            // The first piece of the unnamed stream is the one that carries its size.
            ATTR_TYPE_DATA => {
                facts.needs_data_size() && entry[6] == 0 && le_u64_unchecked_in_chunk(entry, 8) == 0
            }
            _ => false,
        };
        let segment = le_u64_unchecked_in_chunk(entry, 16) & MFT_SEGMENT_NUMBER_MASK;
        if !is_wanted || segment == base_segment {
            continue;
        }
        if le_u32_unchecked_in_chunk(entry, 0) == ATTR_TYPE_DATA {
            size_segment = size_segment.or(Some(segment));
        } else if !wanted.contains(&segment) {
            wanted.push(segment);
        }
    }
    wanted.extend(size_segment.filter(|segment| !wanted.contains(segment)));

    let records: Vec<Vec<u8>> = wanted
        .into_iter()
        .filter_map(|segment| source.record(segment))
        .collect();
    for extension in records.iter().filter_map(|bytes| read_record_facts(bytes)) {
        // The record may have been given to another file since the list was read.
        if extension.base_reference != file_reference {
            continue;
        }
        if facts.name.is_none()
            || (facts.needs_name()
                && extension
                    .name
                    .is_some_and(|name| name.namespace != FILE_NAME_NAMESPACE_DOS))
        {
            facts.name = extension.name.or(facts.name);
        }
        facts.data_size = facts.data_size.or(extension.data_size);
    }
    facts.into_parsed()
}

/// The contents of the record's `$ATTRIBUTE_LIST`, if it has one that can be read.
fn read_attribute_list(
    record: &[u8],
    total_volume_clusters: u64,
    source: &mut impl MftSource,
) -> Option<Vec<u8>> {
    let mut offset = usize::from(read_u16_le(record, OFFSET_FIRST_ATTRIBUTE_OFFSET)?);
    let attr = loop {
        let type_code = read_u32_le(record, offset)?;
        // Attributes are stored in the order of their types.
        if type_code > ATTR_TYPE_ATTRIBUTE_LIST {
            return None;
        }
        let length = usize::try_from(read_u32_le(record, offset + 4)?).ok()?;
        let attr = record.get(offset..offset.checked_add(length)?)?;
        if type_code == ATTR_TYPE_ATTRIBUTE_LIST {
            break attr;
        }
        if length < 24 {
            return None;
        }
        offset += length;
    };
    if *attr.get(8)? == 0 {
        let length = usize::try_from(read_u32_le(attr, 16)?).ok()?;
        let start = usize::from(read_u16_le(attr, 20)?);
        return attr
            .get(start..start.checked_add(length)?)
            .map(<[u8]>::to_vec);
    }
    let length = usize::try_from(read_u64_le(attr, 48)?).ok()?;
    if read_u64_le(attr, 16)? != 0 || length > MAX_ATTRIBUTE_LIST_BYTES {
        return None;
    }
    source.clusters(&decode_data_runs(attr, total_volume_clusters)?, length)
}

fn read_record_facts(record: &[u8]) -> Option<RecordFacts<'_>> {
    let hdr = record.first_chunk::<MINIMUM_MFT_RECORD_HEADER_SIZE>()?;

    let first_attribute_offset = usize::from(le_u16_unchecked_in_chunk(
        hdr,
        OFFSET_FIRST_ATTRIBUTE_OFFSET,
    ));
    let bytes_in_use = usize::try_from(le_u32_unchecked_in_chunk(hdr, OFFSET_BYTES_IN_USE)).ok()?;
    let header_flags = le_u16_unchecked_in_chunk(hdr, OFFSET_FLAGS);

    if bytes_in_use > record.len()
        || first_attribute_offset < OFFSET_BASE_FILE_RECORD_SEGMENT + 8
        || first_attribute_offset >= bytes_in_use
    {
        return None;
    }
    let active = &record[..bytes_in_use];

    let mut have_standard_information = false;
    let mut creation_time = 0u64;
    let mut last_modified_time = 0u64;
    let mut last_access_time = 0u64;
    let mut standard_info_attributes = 0u32;

    let mut parent_ref = 0u64;
    let mut real_size = 0u64;
    let mut allocated_size = 0u64;
    let mut best_namespace = 0xFFu8;
    let mut best_name_range: Option<(usize, usize)> = None;

    let mut have_data_size = false;
    let mut data_logical_size = 0u64;
    let mut data_allocated_size = 0u64;

    let mut offset = first_attribute_offset;
    let mut have_end_marker = false;

    while let Some(rem) = active.get(offset..) {
        let Some(type_bytes) = rem.first_chunk::<4>() else {
            break;
        };
        let type_code = u32::from_le_bytes(*type_bytes);
        if type_code == ATTR_TYPE_END {
            have_end_marker = true;
            break;
        }
        let attr_hdr = rem.first_chunk::<24>()?;
        let record_length = usize::try_from(le_u32_unchecked_in_chunk(attr_hdr, 4)).ok()?;
        if record_length < 24 || record_length > rem.len() {
            return None;
        }
        let attr = &rem[..record_length];
        let form_code = attr_hdr[8];
        let attr_name_length = attr_hdr[9];

        if form_code == 0
            && (type_code == ATTR_TYPE_STANDARD_INFORMATION || type_code == ATTR_TYPE_FILE_NAME)
        {
            let value_length = usize::try_from(le_u32_unchecked_in_chunk(attr_hdr, 16)).ok()?;
            let value_offset = usize::from(le_u16_unchecked_in_chunk(attr_hdr, 20));
            let value_end = value_offset.checked_add(value_length)?;
            if value_offset < 24 || value_end > record_length {
                return None;
            }
            let value = &attr[value_offset..value_end];

            if type_code == ATTR_TYPE_STANDARD_INFORMATION {
                let si = value.first_chunk::<36>()?;
                creation_time = le_u64_unchecked_in_chunk(si, 0);
                last_modified_time = le_u64_unchecked_in_chunk(si, 8);
                last_access_time = le_u64_unchecked_in_chunk(si, 24);
                standard_info_attributes = le_u32_unchecked_in_chunk(si, 32);
                have_standard_information = true;
            } else if let Some(fn_hdr) = value.first_chunk::<66>() {
                let name_length_chars = usize::from(fn_hdr[64]);
                let ns_type = fn_hdr[65];
                let name_bytes = name_length_chars * 2;
                if name_length_chars > 0
                    && 66usize + name_bytes <= value_length
                    && (best_name_range.is_none()
                        || (best_namespace == FILE_NAME_NAMESPACE_DOS
                            && ns_type != FILE_NAME_NAMESPACE_DOS))
                {
                    parent_ref = le_u64_unchecked_in_chunk(fn_hdr, 0);
                    allocated_size = le_u64_unchecked_in_chunk(fn_hdr, 40);
                    real_size = le_u64_unchecked_in_chunk(fn_hdr, 48);
                    best_namespace = ns_type;
                    let name_start = offset + value_offset + 66;
                    best_name_range = Some((name_start, name_start + name_bytes));
                }
            }
        } else if type_code == ATTR_TYPE_DATA && attr_name_length == 0 {
            if form_code == 0 {
                let value_length = usize::try_from(le_u32_unchecked_in_chunk(attr_hdr, 16)).ok()?;
                let value_offset = usize::from(le_u16_unchecked_in_chunk(attr_hdr, 20));
                let value_end = value_offset.checked_add(value_length)?;
                if value_offset < 24 || value_end > record_length {
                    return None;
                }
                if !have_data_size {
                    let logical = u64::try_from(value_length).ok()?;
                    data_logical_size = logical;
                    data_allocated_size = (logical.checked_add(7)?) & !7u64;
                    have_data_size = true;
                }
            } else if form_code == 1 {
                let nr_hdr = attr.first_chunk::<64>()?;
                let lowest_vcn = le_u64_unchecked_in_chunk(nr_hdr, 16);
                if lowest_vcn == 0 && !have_data_size {
                    let attr_flags = le_u16_unchecked_in_chunk(nr_hdr, 12);
                    let compression_unit = nr_hdr[34];
                    let mut alloc_size = le_u64_unchecked_in_chunk(nr_hdr, 40);
                    let data_size = le_u64_unchecked_in_chunk(nr_hdr, 48);
                    if compression_unit != 0
                        && (attr_flags & (ATTR_FLAG_COMPRESSED | ATTR_FLAG_SPARSE)) != 0
                    {
                        let comp_hdr = attr.first_chunk::<72>()?;
                        alloc_size = le_u64_unchecked_in_chunk(comp_hdr, 64);
                    }
                    data_logical_size = data_size;
                    data_allocated_size = alloc_size;
                    have_data_size = true;
                }
            } else {
                return None;
            }
        }

        offset += record_length;
    }

    if !have_end_marker {
        return None;
    }
    Some(RecordFacts {
        base_reference: le_u64_unchecked_in_chunk(hdr, OFFSET_BASE_FILE_RECORD_SEGMENT),
        is_directory: (header_flags & FILE_RECORD_DIRECTORY_FLAG) != 0,
        standard_information: have_standard_information.then_some(StandardInformation {
            creation_time,
            last_modified_time,
            last_access_time,
            file_attributes: standard_info_attributes,
        }),
        name: best_name_range.map(|(start, end)| FileName {
            parent_reference: parent_ref,
            real_size,
            allocated_size,
            namespace: best_namespace,
            utf16_bytes: &active[start..end],
        }),
        data_size: have_data_size.then_some((data_logical_size, data_allocated_size)),
    })
}

/// Decodes the unnamed non-resident `$DATA` (`0x80`) mapping pairs (data runs)
/// of MFT record #0 (`$MFT`).
///
/// Rejects extension records, missing `0xFFFFFFFF` end markers,
/// `$ATTRIBUTE_LIST` (`0x20`), resident/compressed/sparse `$DATA`, sparse runs
/// (`off_bytes == 0`), overflow/negative LCN deltas, out-of-volume extents,
/// `>= 65536` extents, or missing `0x00` terminators.
pub fn parse_mft_data_runs(record: &[u8], total_volume_clusters: u64) -> Option<MftDataRuns> {
    if record.len() < MINIMUM_MFT_RECORD_HEADER_SIZE || total_volume_clusters == 0 {
        return None;
    }

    let base_file_record_segment = read_u64_le(record, OFFSET_BASE_FILE_RECORD_SEGMENT)?;
    if (base_file_record_segment & MFT_SEGMENT_NUMBER_MASK) != 0 {
        return None;
    }

    let first_attribute_offset = usize::from(read_u16_le(record, OFFSET_FIRST_ATTRIBUTE_OFFSET)?);
    let bytes_in_use = usize::try_from(read_u32_le(record, OFFSET_BYTES_IN_USE)?).ok()?;
    if bytes_in_use > record.len()
        || first_attribute_offset < OFFSET_BASE_FILE_RECORD_SEGMENT + 8
        || first_attribute_offset >= bytes_in_use
    {
        return None;
    }
    let record_extent = bytes_in_use;

    let mut data_attr: Option<&[u8]> = None;
    let mut offset = first_attribute_offset;
    let mut have_end_marker = false;

    while record_extent - offset >= 4 {
        let type_code = read_u32_le(record, offset)?;
        if type_code == ATTR_TYPE_END {
            have_end_marker = true;
            break;
        }
        if record_extent - offset < 24 {
            return None;
        }
        let record_length = usize::try_from(read_u32_le(record, offset + 4)?).ok()?;
        if record_length < 24 || record_length > record_extent - offset {
            return None;
        }

        if type_code == ATTR_TYPE_ATTRIBUTE_LIST {
            return None;
        }

        let attr = &record[offset..offset + record_length];
        let form_code = attr[8];
        let attr_name_length = attr[9];
        if type_code == ATTR_TYPE_DATA && attr_name_length == 0 {
            if form_code != 1 || record_length < 64 {
                return None;
            }
            let attr_flags = read_u16_le(attr, 12)?;
            if (attr_flags & (ATTR_FLAG_COMPRESSED | ATTR_FLAG_SPARSE)) != 0 {
                return None;
            }
            let lowest_vcn = read_u64_le(attr, 16)?;
            if lowest_vcn != 0 || data_attr.is_some() {
                return None;
            }
            data_attr = Some(attr);
        }

        offset += record_length;
    }

    if !have_end_marker {
        return None;
    }
    let attr = data_attr?;

    let data_size = read_u64_le(attr, 48)?;
    let valid_data_length = read_u64_le(attr, 56)?;
    let extents = decode_data_runs(attr, total_volume_clusters)?;

    let valid_data_size = if valid_data_length == 0 {
        data_size
    } else {
        data_size.min(valid_data_length)
    };

    Some(MftDataRuns {
        extents,
        valid_data_size,
    })
}

/// Decodes the mapping pairs of the non-resident attribute `attr`, which must not be sparse.
fn decode_data_runs(attr: &[u8], total_volume_clusters: u64) -> Option<Vec<MftExtent>> {
    let data_runs_offset = usize::from(read_u16_le(attr, 32)?);
    if data_runs_offset < 64 || data_runs_offset >= attr.len() {
        return None;
    }

    let mut extents = Vec::new();
    let mut current_lcn = 0u64;
    let mut total_run_clusters = 0u64;
    let mut pos = data_runs_offset;
    let mut saw_terminator = false;

    while pos < attr.len() {
        let header = attr[pos];
        pos += 1;
        if header == 0x00 {
            saw_terminator = true;
            break;
        }

        let len_bytes = usize::from(header & 0x0F);
        let off_bytes = usize::from((header >> 4) & 0x0F);
        if len_bytes == 0 || len_bytes > 8 || off_bytes == 0 || off_bytes > 8 {
            return None;
        }
        if len_bytes + off_bytes > attr.len() - pos {
            return None;
        }

        let mut run_length = 0u64;
        for i in 0..len_bytes {
            run_length |= u64::from(attr[pos + i]) << (i * 8);
        }
        pos += len_bytes;

        let mut raw_delta = 0u64;
        for i in 0..off_bytes {
            raw_delta |= u64::from(attr[pos + i]) << (i * 8);
        }
        if off_bytes < 8 && (attr[pos + off_bytes - 1] & 0x80) != 0 {
            raw_delta |= (!0u64) << (off_bytes * 8);
        }
        pos += off_bytes;

        let lcn_delta = raw_delta as i64;
        if lcn_delta >= 0 {
            current_lcn = current_lcn.checked_add(lcn_delta as u64)?;
        } else {
            current_lcn = current_lcn.checked_sub(lcn_delta.unsigned_abs())?;
        }

        if run_length == 0
            || current_lcn >= total_volume_clusters
            || run_length > total_volume_clusters - current_lcn
            || run_length > total_volume_clusters - total_run_clusters
        {
            return None;
        }
        if extents.len() >= MAX_MFT_DATA_RUN_EXTENTS {
            return None;
        }

        total_run_clusters += run_length;
        extents.push(MftExtent {
            lcn: current_lcn,
            cluster_count: run_length,
        });
    }

    (saw_terminator && !extents.is_empty()).then_some(extents)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_u16_le(buf: &mut [u8], offset: usize, val: u16) {
        buf[offset..offset + 2].copy_from_slice(&val.to_le_bytes());
    }

    fn write_u32_le(buf: &mut [u8], offset: usize, val: u32) {
        buf[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
    }

    fn write_u64_le(buf: &mut [u8], offset: usize, val: u64) {
        buf[offset..offset + 8].copy_from_slice(&val.to_le_bytes());
    }

    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    struct SyntheticMftBuilder {
        buf: Vec<u8>,
        write_pos: usize,
    }

    impl SyntheticMftBuilder {
        fn new(record_size: usize, flags: u16) -> Self {
            let mut buf = vec![0u8; record_size];
            let write_pos = 56usize;
            buf[0..4].copy_from_slice(b"FILE");
            write_u16_le(&mut buf, 4, 48); // USA offset
            write_u16_le(&mut buf, 6, (record_size / 512 + 1) as u16); // USA size
            write_u16_le(&mut buf, 20, write_pos as u16); // first attribute offset
            write_u16_le(&mut buf, 22, flags);
            Self { buf, write_pos }
        }

        fn add_standard_info(&mut self, created: u64, modified: u64, accessed: u64, attrs: u32) {
            const VALUE_LEN: u32 = 48;
            const VALUE_OFF: u16 = 24;
            const REC_LEN: u32 = (VALUE_OFF as u32) + VALUE_LEN;
            let p = self.write_pos;
            write_u32_le(&mut self.buf, p, 0x10);
            write_u32_le(&mut self.buf, p + 4, REC_LEN);
            self.buf[p + 8] = 0; // resident
            write_u32_le(&mut self.buf, p + 16, VALUE_LEN);
            write_u16_le(&mut self.buf, p + 20, VALUE_OFF);
            let v = p + usize::from(VALUE_OFF);
            write_u64_le(&mut self.buf, v, created);
            write_u64_le(&mut self.buf, v + 8, modified);
            write_u64_le(&mut self.buf, v + 24, accessed);
            write_u32_le(&mut self.buf, v + 32, attrs);
            self.write_pos += REC_LEN as usize;
        }

        fn add_file_name(
            &mut self,
            parent_ref: u64,
            alloc_size: u64,
            real_size: u64,
            ns_type: u8,
            name: &[u16],
        ) {
            let value_len = (66 + name.len() * 2) as u32;
            const VALUE_OFF: u16 = 24;
            let rec_len = (u32::from(VALUE_OFF) + value_len + 7) & !7;
            let p = self.write_pos;
            write_u32_le(&mut self.buf, p, 0x30);
            write_u32_le(&mut self.buf, p + 4, rec_len);
            self.buf[p + 8] = 0; // resident
            write_u32_le(&mut self.buf, p + 16, value_len);
            write_u16_le(&mut self.buf, p + 20, VALUE_OFF);
            let v = p + usize::from(VALUE_OFF);
            write_u64_le(&mut self.buf, v, parent_ref);
            write_u64_le(&mut self.buf, v + 40, alloc_size);
            write_u64_le(&mut self.buf, v + 48, real_size);
            self.buf[v + 64] = name.len() as u8;
            self.buf[v + 65] = ns_type;
            for (i, ch) in name.iter().enumerate() {
                write_u16_le(&mut self.buf, v + 66 + i * 2, *ch);
            }
            self.write_pos += rec_len as usize;
        }

        fn set_base_file_record_segment(&mut self, base_ref: u64) {
            write_u64_le(&mut self.buf, 32, base_ref);
        }

        fn add_resident_data(&mut self, secret_payload: &[u8], stream_name: &[u16]) {
            let name_bytes = (stream_name.len() * 2) as u32;
            let name_off: u16 = 24;
            let value_off = ((24 + name_bytes + 7) & !7) as u16;
            let value_len = secret_payload.len() as u32;
            let rec_len = (u32::from(value_off) + value_len + 7) & !7;
            let p = self.write_pos;
            write_u32_le(&mut self.buf, p, 0x80);
            write_u32_le(&mut self.buf, p + 4, rec_len);
            self.buf[p + 8] = 0;
            self.buf[p + 9] = stream_name.len() as u8;
            write_u16_le(
                &mut self.buf,
                p + 10,
                if stream_name.is_empty() { 0 } else { name_off },
            );
            write_u32_le(&mut self.buf, p + 16, value_len);
            write_u16_le(&mut self.buf, p + 20, value_off);
            for (i, ch) in stream_name.iter().enumerate() {
                write_u16_le(&mut self.buf, p + usize::from(name_off) + i * 2, *ch);
            }
            let val_start = p + usize::from(value_off);
            self.buf[val_start..val_start + secret_payload.len()].copy_from_slice(secret_payload);
            self.write_pos += rec_len as usize;
        }

        #[allow(clippy::too_many_arguments)]
        fn add_non_resident_data(
            &mut self,
            lowest_vcn: u64,
            alloc_len: u64,
            data_size: u64,
            stream_name: &[u16],
            attr_flags: u16,
            compression_unit: u8,
            total_allocated: u64,
        ) {
            let has_total_allocated =
                compression_unit != 0 && (attr_flags & (0x0001 | 0x8000)) != 0;
            let base_header_len = if has_total_allocated { 72u32 } else { 64u32 };
            let name_bytes = (stream_name.len() * 2) as u32;
            let rec_len = (base_header_len + name_bytes + 7) & !7;
            let p = self.write_pos;
            write_u32_le(&mut self.buf, p, 0x80);
            write_u32_le(&mut self.buf, p + 4, rec_len);
            self.buf[p + 8] = 1;
            self.buf[p + 9] = stream_name.len() as u8;
            write_u16_le(
                &mut self.buf,
                p + 10,
                if stream_name.is_empty() {
                    0
                } else {
                    base_header_len as u16
                },
            );
            write_u16_le(&mut self.buf, p + 12, attr_flags);
            write_u64_le(&mut self.buf, p + 16, lowest_vcn);
            write_u64_le(&mut self.buf, p + 24, lowest_vcn);
            self.buf[p + 34] = compression_unit;
            write_u64_le(&mut self.buf, p + 40, alloc_len);
            write_u64_le(&mut self.buf, p + 48, data_size);
            write_u64_le(&mut self.buf, p + 56, data_size);
            if has_total_allocated {
                write_u64_le(&mut self.buf, p + 64, total_allocated);
            }
            for (i, ch) in stream_name.iter().enumerate() {
                write_u16_le(&mut self.buf, p + base_header_len as usize + i * 2, *ch);
            }
            self.write_pos += rec_len as usize;
        }

        fn add_attribute_list(&mut self) {
            const REC_LEN: u32 = 32;
            let p = self.write_pos;
            write_u32_le(&mut self.buf, p, 0x20);
            write_u32_le(&mut self.buf, p + 4, REC_LEN);
            self.buf[p + 8] = 0;
            write_u32_le(&mut self.buf, p + 16, 0);
            write_u16_le(&mut self.buf, p + 20, 24);
            self.write_pos += REC_LEN as usize;
        }

        #[allow(clippy::too_many_arguments)]
        fn add_non_resident_data_with_runs(
            &mut self,
            mapping_pairs: &[u8],
            alloc_len: u64,
            data_size: u64,
            valid_data_length: u64,
            attr_flags: u16,
            lowest_vcn: u64,
            data_runs_offset: u16,
        ) {
            let raw_len = u32::from(data_runs_offset) + mapping_pairs.len() as u32;
            let rec_len = (raw_len + 7) & !7;
            let p = self.write_pos;
            write_u32_le(&mut self.buf, p, 0x80);
            write_u32_le(&mut self.buf, p + 4, rec_len);
            self.buf[p + 8] = 1;
            self.buf[p + 9] = 0;
            write_u16_le(&mut self.buf, p + 12, attr_flags);
            write_u64_le(&mut self.buf, p + 16, lowest_vcn);
            write_u64_le(&mut self.buf, p + 24, lowest_vcn);
            write_u16_le(&mut self.buf, p + 32, data_runs_offset);
            write_u64_le(&mut self.buf, p + 40, alloc_len);
            write_u64_le(&mut self.buf, p + 48, data_size);
            write_u64_le(&mut self.buf, p + 56, valid_data_length);
            let run_start = p + usize::from(data_runs_offset);
            self.buf[run_start..run_start + mapping_pairs.len()].copy_from_slice(mapping_pairs);
            self.write_pos += rec_len as usize;
        }

        fn finalize_without_usa(&mut self) {
            write_u32_le(&mut self.buf, self.write_pos, 0xFFFF_FFFF);
            self.write_pos += 8;
            write_u32_le(&mut self.buf, 24, self.write_pos as u32);
        }

        fn finalize(&mut self, usn: u16, write_on_disk_protection: bool) {
            self.finalize_without_usa();

            let sector_count = self.buf.len() / 512;
            let usa_off = 48usize;
            write_u16_le(&mut self.buf, usa_off, usn);
            for s in 0..sector_count {
                let tail_off = (s + 1) * 512 - 2;
                let t0 = self.buf[tail_off];
                let t1 = self.buf[tail_off + 1];
                self.buf[usa_off + (s + 1) * 2] = t0;
                self.buf[usa_off + (s + 1) * 2 + 1] = t1;
                if write_on_disk_protection {
                    write_u16_le(&mut self.buf, tail_off, usn);
                }
            }
        }
    }

    #[test]
    fn fixup_restores_512_byte_strides_even_on_4kn_geometry() {
        let mut b = SyntheticMftBuilder::new(1024, 0x0001);
        b.add_standard_info(1000, 2000, 3000, 0x20);
        b.add_file_name(5, 4096, 1234, 1, &utf16("notes.txt"));
        write_u16_le(&mut b.buf, 510, 0xCAFE);
        write_u16_le(&mut b.buf, 1022, 0xBEEF);
        b.finalize(0x1337, true);

        assert_eq!(apply_fixup_and_validate(&mut b.buf, 4096), FixupResult::Ok);
        assert_eq!(read_u16_le(&b.buf, 510), Some(0xCAFE));
        assert_eq!(read_u16_le(&b.buf, 1022), Some(0xBEEF));

        // Idempotent when NTFS driver already restored sector tails.
        assert_eq!(apply_fixup_and_validate(&mut b.buf, 512), FixupResult::Ok);
        assert_eq!(read_u16_le(&b.buf, 510), Some(0xCAFE));
        assert_eq!(read_u16_le(&b.buf, 1022), Some(0xBEEF));
    }

    #[test]
    fn fixup_rejects_bad_signature_unused_torn_and_malformed_headers() {
        let mut bad_sig = SyntheticMftBuilder::new(1024, 0x0001);
        bad_sig.finalize(0x0042, true);
        bad_sig.buf[0..4].copy_from_slice(b"BAAD");
        assert_eq!(
            apply_fixup_and_validate(&mut bad_sig.buf, 512),
            FixupResult::NotAFileRecord
        );

        let mut unused = SyntheticMftBuilder::new(1024, 0x0000);
        unused.finalize(0x0042, true);
        assert_eq!(
            apply_fixup_and_validate(&mut unused.buf, 512),
            FixupResult::NotInUse
        );

        // Torn sector: sector 0 has USN, sector 1 has mismatched garbage.
        let mut torn = SyntheticMftBuilder::new(1024, 0x0001);
        write_u16_le(&mut torn.buf, 510, 0x1111);
        write_u16_le(&mut torn.buf, 1022, 0x2222);
        torn.finalize(0x0042, true);
        write_u16_le(&mut torn.buf, 1022, 0x9999);
        assert_eq!(
            apply_fixup_and_validate(&mut torn.buf, 512),
            FixupResult::Malformed
        );

        // Mixed: sector 0 already restored, sector 1 still protected -> Malformed.
        let mut mixed = SyntheticMftBuilder::new(1024, 0x0001);
        write_u16_le(&mut mixed.buf, 510, 0x1111);
        write_u16_le(&mut mixed.buf, 1022, 0x2222);
        mixed.finalize(0x0042, true);
        write_u16_le(&mut mixed.buf, 510, 0x1111);
        assert_eq!(
            apply_fixup_and_validate(&mut mixed.buf, 512),
            FixupResult::Malformed
        );

        // Bad sizes and 0 bytes_per_sector.
        assert_eq!(
            apply_fixup_and_validate(&mut [], 512),
            FixupResult::Malformed
        );
        assert_eq!(
            apply_fixup_and_validate(&mut torn.buf[..511].to_vec(), 512),
            FixupResult::Malformed
        );
        assert_eq!(
            apply_fixup_and_validate(&mut torn.buf[..600].to_vec(), 512),
            FixupResult::Malformed
        );
        let mut valid_for_zero_bps = SyntheticMftBuilder::new(1024, 0x0001);
        valid_for_zero_bps.finalize(0x0042, true);
        assert_eq!(
            apply_fixup_and_validate(&mut valid_for_zero_bps.buf, 0),
            FixupResult::Malformed
        );

        // Odd USA offset.
        let mut bad_usa = SyntheticMftBuilder::new(1024, 0x0001);
        bad_usa.finalize(0x0042, true);
        write_u16_le(&mut bad_usa.buf, 4, 49);
        assert_eq!(
            apply_fixup_and_validate(&mut bad_usa.buf, 512),
            FixupResult::Malformed
        );

        // USA end exceeding 510.
        let mut usa_overflow = SyntheticMftBuilder::new(1024, 0x0001);
        usa_overflow.finalize(0x0042, true);
        write_u16_le(&mut usa_overflow.buf, 4, 506);
        assert_eq!(
            apply_fixup_and_validate(&mut usa_overflow.buf, 512),
            FixupResult::Malformed
        );
    }

    #[test]
    fn prefers_win32_name_merges_directory_flag_and_never_forwards_data() {
        let mut dir = SyntheticMftBuilder::new(1024, 0x0001 | 0x0002);
        dir.add_standard_info(111, 222, 333, 0x0000_0001);
        dir.add_file_name(5, 0, 0, 2, &utf16("LONGFO~1"));
        dir.add_file_name(5, 8192, 4096, 1, &utf16("LongFolderName"));
        dir.add_resident_data(b"TOP_SECRET_RESIDENT_FILE_CONTENT", &[]);
        dir.finalize(0x0101, true);

        assert_eq!(apply_fixup_and_validate(&mut dir.buf, 512), FixupResult::Ok);
        let parsed = parse_mft_attributes(&dir.buf).expect("valid dir record");
        assert_eq!(parsed.file_name, utf16("LongFolderName"));
        assert_eq!(parsed.parent_file_reference_number, 5);
        assert_eq!(parsed.creation_time, 111);
        assert_eq!(parsed.last_modified_time, 222);
        assert_eq!(parsed.last_access_time, 333);
        assert_eq!(parsed.size_bytes, 4096);
        assert_eq!(parsed.allocated_size_bytes, 8192);
        assert_eq!(parsed.file_attributes & 0x10, 0x10);
        assert_eq!(parsed.file_attributes & 0x01, 0x01);

        // DOS-only record still succeeds when no Win32 name exists.
        let mut dos_only = SyntheticMftBuilder::new(1024, 0x0001);
        dos_only.add_standard_info(1, 2, 3, 0x20);
        dos_only.add_file_name(5, 512, 12, 2, &utf16("SHORT.TXT"));
        dos_only.finalize(0x0202, true);
        assert_eq!(
            apply_fixup_and_validate(&mut dos_only.buf, 512),
            FixupResult::Ok
        );
        let parsed_dos = parse_mft_attributes(&dos_only.buf).expect("dos-only record");
        assert_eq!(parsed_dos.file_name, utf16("SHORT.TXT"));
    }

    #[test]
    fn isolates_malformed_attributes_without_infinite_loops() {
        // Zero-length attribute record.
        let mut zero_len = SyntheticMftBuilder::new(1024, 0x0001);
        zero_len.add_standard_info(1, 2, 3, 0);
        let bad_attr_pos = zero_len.write_pos;
        write_u32_le(&mut zero_len.buf, bad_attr_pos, 0x30);
        write_u32_le(&mut zero_len.buf, bad_attr_pos + 4, 0);
        write_u32_le(&mut zero_len.buf, 24, 512);
        assert!(parse_mft_attributes(&zero_len.buf).is_none());

        // Truncated $STANDARD_INFORMATION (< 36 bytes).
        let mut short_si = SyntheticMftBuilder::new(1024, 0x0001);
        let p = short_si.write_pos;
        write_u32_le(&mut short_si.buf, p, 0x10);
        write_u32_le(&mut short_si.buf, p + 4, 48);
        short_si.buf[p + 8] = 0;
        write_u32_le(&mut short_si.buf, p + 16, 20);
        write_u16_le(&mut short_si.buf, p + 20, 24);
        short_si.write_pos += 48;
        short_si.add_file_name(5, 0, 0, 1, &utf16("file.txt"));
        short_si.finalize(0x0005, false);
        assert!(parse_mft_attributes(&short_si.buf).is_none());

        // Missing end marker.
        let mut no_end = SyntheticMftBuilder::new(1024, 0x0001);
        no_end.add_standard_info(1, 2, 3, 0);
        no_end.add_file_name(5, 0, 0, 1, &utf16("file.txt"));
        write_u32_le(&mut no_end.buf, 24, no_end.write_pos as u32);
        assert!(parse_mft_attributes(&no_end.buf).is_none());

        // Value offset + length exceeding attribute record length.
        let mut overflow_val = SyntheticMftBuilder::new(1024, 0x0001);
        overflow_val.add_standard_info(1, 2, 3, 0);
        let fn_pos = overflow_val.write_pos;
        overflow_val.add_file_name(5, 0, 0, 1, &utf16("abc"));
        write_u32_le(&mut overflow_val.buf, fn_pos + 16, 999);
        overflow_val.finalize(0x0007, false);
        assert!(parse_mft_attributes(&overflow_val.buf).is_none());
    }

    #[test]
    fn unnamed_resident_data_header_supplies_rounded_size_without_forwarding_content() {
        let mut b13 = SyntheticMftBuilder::new(1024, 0x0001);
        b13.add_standard_info(10, 20, 30, 0x20);
        b13.add_file_name(5, 0, 0, 1, &utf16("small.txt"));
        b13.add_resident_data(b"SECRET_13BYTE", &[]);
        b13.finalize(0x0301, true);
        assert_eq!(apply_fixup_and_validate(&mut b13.buf, 512), FixupResult::Ok);
        let p13 = parse_mft_attributes(&b13.buf).expect("13-byte resident");
        assert_eq!(p13.size_bytes, 13);
        assert_eq!(p13.allocated_size_bytes, 16);

        let mut b0 = SyntheticMftBuilder::new(1024, 0x0001);
        b0.add_standard_info(10, 20, 30, 0x20);
        b0.add_file_name(5, 4096, 999, 1, &utf16("empty.txt"));
        b0.add_resident_data(b"", &[]);
        b0.finalize(0x0302, true);
        assert_eq!(apply_fixup_and_validate(&mut b0.buf, 512), FixupResult::Ok);
        let p0 = parse_mft_attributes(&b0.buf).expect("0-byte resident");
        assert_eq!(p0.size_bytes, 0);
        assert_eq!(p0.allocated_size_bytes, 0);

        let mut b8 = SyntheticMftBuilder::new(1024, 0x0001);
        b8.add_standard_info(10, 20, 30, 0x20);
        b8.add_file_name(5, 0, 0, 1, &utf16("exact8.bin"));
        b8.add_resident_data(b"12345678", &[]);
        b8.finalize(0x0303, true);
        assert_eq!(apply_fixup_and_validate(&mut b8.buf, 512), FixupResult::Ok);
        let p8 = parse_mft_attributes(&b8.buf).expect("8-byte resident");
        assert_eq!(p8.size_bytes, 8);
        assert_eq!(p8.allocated_size_bytes, 8);
    }

    #[test]
    fn non_resident_data_overrides_stale_file_name_ignores_ads_and_rejects_malformed() {
        let mut primary = SyntheticMftBuilder::new(1024, 0x0001);
        primary.add_standard_info(100, 200, 300, 0x20);
        primary.add_file_name(5, 4096, 100, 1, &utf16("growing.log"));
        primary.add_non_resident_data(0, 65536, 54321, &[], 0, 0, 0);
        primary.finalize(0x0401, true);
        assert_eq!(
            apply_fixup_and_validate(&mut primary.buf, 512),
            FixupResult::Ok
        );
        let parsed_primary = parse_mft_attributes(&primary.buf).expect("primary non-resident");
        assert_eq!(parsed_primary.size_bytes, 54321);
        assert_eq!(parsed_primary.allocated_size_bytes, 65536);

        let mut compressed = SyntheticMftBuilder::new(1024, 0x0001);
        compressed.add_standard_info(100, 200, 300, 0x20);
        compressed.add_file_name(5, 4096, 100, 1, &utf16("compressed.bin"));
        compressed.add_non_resident_data(0, 65536, 54321, &[], 0x0001, 4, 16384);
        compressed.finalize(0x0402, true);
        assert_eq!(
            apply_fixup_and_validate(&mut compressed.buf, 512),
            FixupResult::Ok
        );
        let parsed_comp = parse_mft_attributes(&compressed.buf).expect("compressed non-resident");
        assert_eq!(parsed_comp.size_bytes, 54321);
        assert_eq!(parsed_comp.allocated_size_bytes, 16384);

        let mut ads_and_extents = SyntheticMftBuilder::new(1024, 0x0001);
        ads_and_extents.add_standard_info(100, 200, 300, 0x20);
        ads_and_extents.add_file_name(5, 4096, 100, 1, &utf16("video.mp4"));
        ads_and_extents.add_resident_data(b"ZoneId=3", &utf16("Zone.Identifier"));
        ads_and_extents.add_non_resident_data(0, 1_048_576, 999_999, &utf16("AltStream"), 0, 0, 0);
        ads_and_extents.add_non_resident_data(16, 888_888, 777_777, &[], 0, 0, 0);
        ads_and_extents.add_non_resident_data(0, 32_768, 25_000, &[], 0, 0, 0);
        ads_and_extents.finalize(0x0403, true);
        assert_eq!(
            apply_fixup_and_validate(&mut ads_and_extents.buf, 512),
            FixupResult::Ok
        );
        let parsed_mixed = parse_mft_attributes(&ads_and_extents.buf).expect("ads + primary");
        assert_eq!(parsed_mixed.size_bytes, 25_000);
        assert_eq!(parsed_mixed.allocated_size_bytes, 32_768);

        let mut ads_only = SyntheticMftBuilder::new(1024, 0x0001);
        ads_only.add_standard_info(100, 200, 300, 0x20);
        ads_only.add_file_name(5, 8192, 2500, 1, &utf16("fallback.dat"));
        ads_only.add_non_resident_data(0, 1_048_576, 999_999, &utf16("Zone.Identifier"), 0, 0, 0);
        ads_only.add_non_resident_data(8, 65_536, 40_000, &[], 0, 0, 0);
        ads_only.finalize(0x0404, true);
        assert_eq!(
            apply_fixup_and_validate(&mut ads_only.buf, 512),
            FixupResult::Ok
        );
        let parsed_fallback = parse_mft_attributes(&ads_only.buf).expect("ads fallback");
        assert_eq!(parsed_fallback.size_bytes, 2500);
        assert_eq!(parsed_fallback.allocated_size_bytes, 8192);

        // Malformed resident $DATA valueLength > recordLength.
        let mut bad_res_len = SyntheticMftBuilder::new(1024, 0x0001);
        bad_res_len.add_standard_info(1, 2, 3, 0x20);
        bad_res_len.add_file_name(5, 0, 0, 1, &utf16("bad1.bin"));
        let pos = bad_res_len.write_pos;
        bad_res_len.add_resident_data(b"abcd", &[]);
        write_u32_le(&mut bad_res_len.buf, pos + 16, 512);
        bad_res_len.finalize(0x0405, false);
        assert!(parse_mft_attributes(&bad_res_len.buf).is_none());

        // Malformed resident $DATA valueOffset < 24.
        let mut bad_res_off = SyntheticMftBuilder::new(1024, 0x0001);
        bad_res_off.add_standard_info(1, 2, 3, 0x20);
        bad_res_off.add_file_name(5, 0, 0, 1, &utf16("bad2.bin"));
        let pos = bad_res_off.write_pos;
        bad_res_off.add_resident_data(b"abcd", &[]);
        write_u16_le(&mut bad_res_off.buf, pos + 20, 16);
        bad_res_off.finalize(0x0406, false);
        assert!(parse_mft_attributes(&bad_res_off.buf).is_none());

        // Malformed non-resident $DATA recordLength < 64.
        let mut bad_nr_short = SyntheticMftBuilder::new(1024, 0x0001);
        bad_nr_short.add_standard_info(1, 2, 3, 0x20);
        bad_nr_short.add_file_name(5, 0, 0, 1, &utf16("bad3.bin"));
        let pos = bad_nr_short.write_pos;
        write_u32_le(&mut bad_nr_short.buf, pos, 0x80);
        write_u32_le(&mut bad_nr_short.buf, pos + 4, 48);
        bad_nr_short.buf[pos + 8] = 1;
        bad_nr_short.write_pos += 48;
        bad_nr_short.finalize(0x0407, false);
        assert!(parse_mft_attributes(&bad_nr_short.buf).is_none());

        // Malformed compressed non-resident $DATA recordLength == 64 (< 72).
        let mut bad_comp_short = SyntheticMftBuilder::new(1024, 0x0001);
        bad_comp_short.add_standard_info(1, 2, 3, 0x20);
        bad_comp_short.add_file_name(5, 0, 0, 1, &utf16("bad4.bin"));
        let pos = bad_comp_short.write_pos;
        write_u32_le(&mut bad_comp_short.buf, pos, 0x80);
        write_u32_le(&mut bad_comp_short.buf, pos + 4, 64);
        bad_comp_short.buf[pos + 8] = 1;
        write_u16_le(&mut bad_comp_short.buf, pos + 12, 0x0001);
        write_u64_le(&mut bad_comp_short.buf, pos + 16, 0);
        bad_comp_short.buf[pos + 34] = 4;
        bad_comp_short.write_pos += 64;
        bad_comp_short.finalize(0x0408, false);
        assert!(parse_mft_attributes(&bad_comp_short.buf).is_none());

        // Invalid form code (2).
        let mut bad_form = SyntheticMftBuilder::new(1024, 0x0001);
        bad_form.add_standard_info(1, 2, 3, 0x20);
        bad_form.add_file_name(5, 0, 0, 1, &utf16("bad5.bin"));
        let pos = bad_form.write_pos;
        write_u32_le(&mut bad_form.buf, pos, 0x80);
        write_u32_le(&mut bad_form.buf, pos + 4, 64);
        bad_form.buf[pos + 8] = 2;
        bad_form.write_pos += 64;
        bad_form.finalize(0x0409, false);
        assert!(parse_mft_attributes(&bad_form.buf).is_none());
    }

    #[test]
    fn rejects_extension_records_with_non_zero_base_file_record_segment() {
        let mut ext = SyntheticMftBuilder::new(1024, 0x0001);
        ext.set_base_file_record_segment(0x0001_0000_0000_002A);
        ext.add_standard_info(10, 20, 30, 0x20);
        ext.add_file_name(5, 4096, 123, 1, &utf16("extension_child.txt"));
        ext.finalize(0x0501, true);
        assert_eq!(apply_fixup_and_validate(&mut ext.buf, 512), FixupResult::Ok);
        assert!(parse_mft_attributes(&ext.buf).is_none());

        let mut ext_min = SyntheticMftBuilder::new(1024, 0x0001);
        ext_min.set_base_file_record_segment(1);
        ext_min.add_standard_info(10, 20, 30, 0x20);
        ext_min.add_file_name(5, 4096, 123, 1, &utf16("ext_min.txt"));
        ext_min.finalize(0x0502, true);
        assert_eq!(
            apply_fixup_and_validate(&mut ext_min.buf, 512),
            FixupResult::Ok
        );
        assert!(parse_mft_attributes(&ext_min.buf).is_none());

        let mut base = SyntheticMftBuilder::new(1024, 0x0001);
        base.set_base_file_record_segment(0);
        base.add_standard_info(10, 20, 30, 0x20);
        base.add_file_name(5, 4096, 123, 1, &utf16("base_record.txt"));
        base.finalize(0x0503, true);
        assert_eq!(
            apply_fixup_and_validate(&mut base.buf, 512),
            FixupResult::Ok
        );
        let parsed = parse_mft_attributes(&base.buf).expect("base record");
        assert_eq!(parsed.file_name, utf16("base_record.txt"));
    }

    #[test]
    fn fixup_fast_and_general_paths_handle_non_1024_and_edge_usa_offsets() {
        // 4096-byte (8-sector) record takes the general path.
        let mut r4k = SyntheticMftBuilder::new(4096, 0x0001);
        r4k.add_standard_info(1, 2, 3, 0x20);
        r4k.add_file_name(5, 4096, 100, 1, &utf16("fourk.bin"));
        write_u16_le(&mut r4k.buf, 510, 0xA001);
        write_u16_le(&mut r4k.buf, 4094, 0xA008);
        r4k.finalize(0x4444, true);
        assert_eq!(
            apply_fixup_and_validate(&mut r4k.buf, 4096),
            FixupResult::Ok
        );
        assert_eq!(read_u16_le(&r4k.buf, 510), Some(0xA001));
        assert_eq!(read_u16_le(&r4k.buf, 4094), Some(0xA008));
        // Idempotent second call.
        assert_eq!(
            apply_fixup_and_validate(&mut r4k.buf, 4096),
            FixupResult::Ok
        );

        // 1024-byte record with exact max valid USA offset (504 -> ends at 510).
        let mut max_usa = SyntheticMftBuilder::new(1024, 0x0001);
        max_usa.finalize_without_usa();
        write_u16_le(&mut max_usa.buf, 4, 504);
        write_u16_le(&mut max_usa.buf, 6, 3);
        write_u16_le(&mut max_usa.buf, 504, 0x7777); // USN
        write_u16_le(&mut max_usa.buf, 506, 0x1234); // true sector 0 tail
        write_u16_le(&mut max_usa.buf, 508, 0x5678); // true sector 1 tail
        write_u16_le(&mut max_usa.buf, 510, 0x7777);
        write_u16_le(&mut max_usa.buf, 1022, 0x7777);
        assert_eq!(
            apply_fixup_and_validate(&mut max_usa.buf, 512),
            FixupResult::Ok
        );
        assert_eq!(read_u16_le(&max_usa.buf, 510), Some(0x1234));
        assert_eq!(read_u16_le(&max_usa.buf, 1022), Some(0x5678));

        // Win32 before DOS still retains Win32 name.
        let mut win_first = SyntheticMftBuilder::new(1024, 0x0001);
        win_first.add_standard_info(1, 2, 3, 0x20);
        win_first.add_file_name(5, 8192, 500, 1, &utf16("PrimaryLongName.txt"));
        win_first.add_file_name(5, 4096, 100, 2, &utf16("PRIMAR~1.TXT"));
        win_first.finalize(0x0909, true);
        assert_eq!(
            apply_fixup_and_validate(&mut win_first.buf, 512),
            FixupResult::Ok
        );
        let parsed = parse_mft_attributes(&win_first.buf).expect("win-first");
        assert_eq!(parsed.file_name, utf16("PrimaryLongName.txt"));
        assert_eq!(parsed.size_bytes, 500);
    }

    #[test]
    fn parse_mft_data_runs_decodes_multi_run_deltas_and_clamps_valid_data_size() {
        let runs = [
            0x21, 0x10, 0x34, 0x12, // len=16, delta=+4660 -> lcn=4660
            0x22, 0x2C, 0x01, 0x38, 0xFF, // len=300, delta=-200 -> lcn=4460
            0x11, 0x05, 0xC4, // len=5, delta=-60 -> lcn=4400
            0x31, 0x08, 0x00, 0x00, 0x01, // len=8, delta=+65536 -> lcn=69936
            0x00,
        ];

        let mut zero_vdl = SyntheticMftBuilder::new(1024, 0x0001);
        zero_vdl.add_standard_info(10, 20, 30, 0x06);
        zero_vdl.add_file_name(5, 0, 0, 1, &utf16("$MFT"));
        zero_vdl.add_non_resident_data_with_runs(&runs, 1_347_584, 1_048_576, 0, 0, 0, 64);
        zero_vdl.finalize(0x0601, true);
        assert_eq!(
            apply_fixup_and_validate(&mut zero_vdl.buf, 512),
            FixupResult::Ok
        );
        let decoded = parse_mft_data_runs(&zero_vdl.buf, 100_000).expect("runs");
        assert_eq!(
            decoded.extents,
            vec![
                MftExtent {
                    lcn: 4660,
                    cluster_count: 16
                },
                MftExtent {
                    lcn: 4460,
                    cluster_count: 300
                },
                MftExtent {
                    lcn: 4400,
                    cluster_count: 5
                },
                MftExtent {
                    lcn: 69936,
                    cluster_count: 8
                },
            ]
        );
        assert_eq!(decoded.valid_data_size, 1_048_576);

        let mut smaller_vdl = SyntheticMftBuilder::new(1024, 0x0001);
        smaller_vdl.add_standard_info(10, 20, 30, 0x06);
        smaller_vdl.add_file_name(5, 0, 0, 1, &utf16("$MFT"));
        smaller_vdl.add_non_resident_data_with_runs(&runs, 1_347_584, 1_048_576, 524_288, 0, 0, 64);
        smaller_vdl.finalize(0x0602, true);
        assert_eq!(
            apply_fixup_and_validate(&mut smaller_vdl.buf, 512),
            FixupResult::Ok
        );
        let decoded_smaller = parse_mft_data_runs(&smaller_vdl.buf, 100_000).expect("smaller vdl");
        assert_eq!(decoded_smaller.valid_data_size, 524_288);

        let mut larger_vdl = SyntheticMftBuilder::new(1024, 0x0001);
        larger_vdl.add_standard_info(10, 20, 30, 0x06);
        larger_vdl.add_file_name(5, 0, 0, 1, &utf16("$MFT"));
        larger_vdl
            .add_non_resident_data_with_runs(&runs, 1_347_584, 1_048_576, 2_097_152, 0, 0, 64);
        larger_vdl.finalize(0x0603, true);
        assert_eq!(
            apply_fixup_and_validate(&mut larger_vdl.buf, 512),
            FixupResult::Ok
        );
        let decoded_larger = parse_mft_data_runs(&larger_vdl.buf, 100_000).expect("larger vdl");
        assert_eq!(decoded_larger.valid_data_size, 1_048_576);
    }

    #[test]
    fn parse_mft_data_runs_rejects_attribute_list_sparse_negative_overflow_and_limits() {
        let simple_run = [0x11, 0x32, 0x64, 0x00]; // lcn=100, count=50

        // 1) $ATTRIBUTE_LIST (0x20) present.
        let mut with_attr_list = SyntheticMftBuilder::new(1024, 0x0001);
        with_attr_list.add_standard_info(10, 20, 30, 0x06);
        with_attr_list.add_attribute_list();
        with_attr_list.add_non_resident_data_with_runs(
            &simple_run,
            204_800,
            204_800,
            204_800,
            0,
            0,
            64,
        );
        with_attr_list.finalize(0x0701, true);
        assert_eq!(
            apply_fixup_and_validate(&mut with_attr_list.buf, 512),
            FixupResult::Ok
        );
        assert!(parse_mft_data_runs(&with_attr_list.buf, 1000).is_none());

        // 2) Sparse run (off_bytes == 0).
        let mut sparse_run = SyntheticMftBuilder::new(1024, 0x0001);
        sparse_run.add_standard_info(10, 20, 30, 0x06);
        sparse_run.add_non_resident_data_with_runs(
            &[0x01, 0x10, 0x00],
            65_536,
            65_536,
            65_536,
            0,
            0,
            64,
        );
        sparse_run.finalize(0x0702, true);
        assert_eq!(
            apply_fixup_and_validate(&mut sparse_run.buf, 512),
            FixupResult::Ok
        );
        assert!(parse_mft_data_runs(&sparse_run.buf, 1000).is_none());

        // 3) Compressed/sparse $DATA flags.
        let mut compressed_data = SyntheticMftBuilder::new(1024, 0x0001);
        compressed_data.add_standard_info(10, 20, 30, 0x06);
        compressed_data.add_non_resident_data_with_runs(
            &simple_run,
            204_800,
            204_800,
            204_800,
            0x0001,
            0,
            64,
        );
        compressed_data.finalize(0x0708, true);
        assert!(parse_mft_data_runs(&compressed_data.buf, 1000).is_none());

        // 4) Negative accumulated LCN (+10 then -11 = -1).
        let mut negative_lcn = SyntheticMftBuilder::new(1024, 0x0001);
        negative_lcn.add_standard_info(10, 20, 30, 0x06);
        negative_lcn.add_non_resident_data_with_runs(
            &[0x11, 0x04, 0x0A, 0x11, 0x04, 0xF5, 0x00],
            32_768,
            32_768,
            32_768,
            0,
            0,
            64,
        );
        negative_lcn.finalize(0x0703, true);
        assert!(parse_mft_data_runs(&negative_lcn.buf, 1000).is_none());

        // 5) LCN addition overflow (u64::MAX - 5, then +10).
        let mut overflow_lcn = SyntheticMftBuilder::new(1024, 0x0001);
        overflow_lcn.add_standard_info(10, 20, 30, 0x06);
        let max_minus_5 = (u64::MAX - 5).to_le_bytes();
        let mut overflow_runs = vec![0x81, 0x01];
        overflow_runs.extend_from_slice(&max_minus_5);
        overflow_runs.extend_from_slice(&[0x11, 0x01, 0x0A, 0x00]);
        overflow_lcn.add_non_resident_data_with_runs(&overflow_runs, 8192, 8192, 8192, 0, 0, 64);
        overflow_lcn.finalize(0x0709, true);
        assert!(parse_mft_data_runs(&overflow_lcn.buf, u64::MAX).is_none());

        // 6) Out-of-volume extent (lcn=100, count=50 -> requires >= 150 clusters).
        let mut out_of_vol = SyntheticMftBuilder::new(1024, 0x0001);
        out_of_vol.add_standard_info(10, 20, 30, 0x06);
        out_of_vol.add_non_resident_data_with_runs(
            &simple_run,
            204_800,
            204_800,
            204_800,
            0,
            0,
            64,
        );
        out_of_vol.finalize(0x0704, true);
        assert!(parse_mft_data_runs(&out_of_vol.buf, 149).is_none());
        assert!(parse_mft_data_runs(&out_of_vol.buf, 0).is_none());
        assert!(parse_mft_data_runs(&out_of_vol.buf, 150).is_some());

        // 7) Truncated mapping pair.
        let mut truncated_run = SyntheticMftBuilder::new(1024, 0x0001);
        truncated_run.add_standard_info(10, 20, 30, 0x06);
        truncated_run.add_non_resident_data_with_runs(
            &[0x44, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07],
            4096,
            4096,
            4096,
            0,
            0,
            64,
        );
        truncated_run.finalize(0x0705, true);
        assert!(parse_mft_data_runs(&truncated_run.buf, 100_000).is_none());

        // 8) Missing 0x00 terminator before end of attribute.
        let mut no_terminator = SyntheticMftBuilder::new(1024, 0x0001);
        no_terminator.add_standard_info(10, 20, 30, 0x06);
        no_terminator.add_non_resident_data_with_runs(
            &[0x21, 0x04, 0x0A, 0x00, 0x21, 0x04, 0x05, 0x00],
            32_768,
            32_768,
            32_768,
            0,
            0,
            64,
        );
        no_terminator.finalize(0x0706, true);
        assert!(parse_mft_data_runs(&no_terminator.buf, 100_000).is_none());

        // 9) Resident $DATA and too-small buffer.
        let mut resident_only = SyntheticMftBuilder::new(1024, 0x0001);
        resident_only.add_standard_info(10, 20, 30, 0x06);
        resident_only.add_resident_data(b"not_nonresident", &[]);
        resident_only.finalize(0x0707, true);
        assert!(parse_mft_data_runs(&resident_only.buf, 1000).is_none());
        assert!(parse_mft_data_runs(&[0u8; 16], 1000).is_none());

        // 10) Exact limit (65_536 extents) succeeds, while 65_537 extents (> MAX_MFT_DATA_RUN_EXTENTS) is rejected.
        // Uses finalize_without_usa() so large records do not overwrite attribute headers with USA entries.
        let mut at_limit_runs = Vec::with_capacity(MAX_MFT_DATA_RUN_EXTENTS * 3 + 1);
        for _ in 0..MAX_MFT_DATA_RUN_EXTENTS {
            at_limit_runs.extend_from_slice(&[0x11, 0x01, 0x01]);
        }
        at_limit_runs.push(0x00);
        let at_limit_rec_len = (64 + at_limit_runs.len() + 7) & !7;
        let at_limit_record_size = 512 + at_limit_rec_len + 64;
        let mut at_limit_mft = SyntheticMftBuilder::new(at_limit_record_size, 0x0001);
        at_limit_mft.add_standard_info(10, 20, 30, 0x06);
        at_limit_mft.add_non_resident_data_with_runs(
            &at_limit_runs,
            1_000_000_000,
            1_000_000_000,
            1_000_000_000,
            0,
            0,
            64,
        );
        at_limit_mft.finalize_without_usa();
        let parsed_at_limit = parse_mft_data_runs(&at_limit_mft.buf, 1_000_000)
            .expect("65_536 extents should succeed");
        assert_eq!(parsed_at_limit.extents.len(), MAX_MFT_DATA_RUN_EXTENTS);

        let mut over_limit_runs = Vec::with_capacity((MAX_MFT_DATA_RUN_EXTENTS + 1) * 3 + 1);
        for _ in 0..=MAX_MFT_DATA_RUN_EXTENTS {
            over_limit_runs.extend_from_slice(&[0x11, 0x01, 0x01]);
        }
        over_limit_runs.push(0x00);
        let over_limit_rec_len = (64 + over_limit_runs.len() + 7) & !7;
        let over_limit_record_size = 512 + over_limit_rec_len + 64;
        let mut over_limit_mft = SyntheticMftBuilder::new(over_limit_record_size, 0x0001);
        over_limit_mft.add_standard_info(10, 20, 30, 0x06);
        over_limit_mft.add_non_resident_data_with_runs(
            &over_limit_runs,
            1_000_000_000,
            1_000_000_000,
            1_000_000_000,
            0,
            0,
            64,
        );
        over_limit_mft.finalize_without_usa();
        assert!(parse_mft_data_runs(&over_limit_mft.buf, 1_000_000).is_none());
    }

    #[derive(Default)]
    struct FakeSource {
        records: std::collections::HashMap<u64, Vec<u8>>,
        clusters: Vec<u8>,
        reads: usize,
    }

    impl MftSource for FakeSource {
        fn record(&mut self, segment: u64) -> Option<Vec<u8>> {
            self.reads += 1;
            self.records.get(&segment).cloned()
        }

        fn clusters(&mut self, extents: &[MftExtent], length: usize) -> Option<Vec<u8>> {
            self.reads += 1;
            assert_eq!(
                extents,
                [MftExtent {
                    lcn: 7,
                    cluster_count: 1
                }]
            );
            self.clusters.get(..length).map(<[u8]>::to_vec)
        }
    }

    const FILE: u64 = (3 << 48) | 100;

    fn list_entry(type_code: u32, lowest_vcn: u64, segment: u64) -> Vec<u8> {
        let mut entry = vec![0u8; 32];
        write_u32_le(&mut entry, 0, type_code);
        write_u16_le(&mut entry, 4, 32);
        entry[7] = 26;
        write_u64_le(&mut entry, 8, lowest_vcn);
        write_u64_le(&mut entry, 16, (1 << 48) | segment);
        entry
    }

    fn write_attribute_list(b: &mut SyntheticMftBuilder, list: &[u8], resident: bool) {
        let p = b.write_pos;
        let length = if resident { 24 + list.len() } else { 72 };
        write_u32_le(&mut b.buf, p, 0x20);
        write_u32_le(&mut b.buf, p + 4, length as u32);
        if resident {
            write_u32_le(&mut b.buf, p + 16, list.len() as u32);
            write_u16_le(&mut b.buf, p + 20, 24);
            b.buf[p + 24..p + length].copy_from_slice(list);
        } else {
            b.buf[p + 8] = 1;
            write_u16_le(&mut b.buf, p + 32, 64);
            write_u64_le(&mut b.buf, p + 48, list.len() as u64);
            // One cluster at cluster 7.
            b.buf[p + 64..p + 67].copy_from_slice(&[0x11, 1, 7]);
        }
        b.write_pos += length;
    }

    fn extension(base: u64, fill: impl FnOnce(&mut SyntheticMftBuilder)) -> Vec<u8> {
        let mut b = SyntheticMftBuilder::new(1024, 0x0001);
        b.set_base_file_record_segment(base);
        fill(&mut b);
        b.finalize_without_usa();
        b.buf
    }

    #[test]
    fn p3_size_and_name_are_found_in_extension_records() {
        let list = [
            list_entry(0x10, 0, 100),
            list_entry(0x30, 0, 100),
            list_entry(0x30, 0, 200),
            list_entry(0x80, 0, 201),
            list_entry(0x80, 5000, 202),
        ]
        .concat();
        for resident in [true, false] {
            let mut base = SyntheticMftBuilder::new(1024, 0x0001);
            base.add_standard_info(1, 2, 3, 0x20);
            write_attribute_list(&mut base, &list, resident);
            base.add_file_name(5, 0, 0, 2, &utf16("VERYLO~1.VHD"));
            base.finalize_without_usa();
            let mut source = FakeSource {
                clusters: list.clone(),
                ..Default::default()
            };
            source.records.insert(
                200,
                extension(FILE, |b| {
                    b.add_file_name(6, 0, 0, 1, &utf16("Very long name.vhdx"));
                }),
            );
            source.records.insert(
                201,
                extension(FILE, |b| {
                    b.add_non_resident_data(0, 8192, 7000, &[], 0, 0, 0);
                }),
            );
            let parsed = parse_mft_file(&base.buf, FILE, 1000, &mut source).unwrap();
            assert_eq!(parsed.file_name, utf16("Very long name.vhdx"));
            assert_eq!(parsed.parent_file_reference_number, 6);
            assert_eq!(
                (parsed.size_bytes, parsed.allocated_size_bytes),
                (7000, 8192)
            );
            assert_eq!(parsed.creation_time, 1);
            assert_eq!(source.reads, if resident { 2 } else { 3 });

            // Records that belong to another file by now say nothing about this one.
            for record in source.records.values_mut() {
                write_u64_le(record, 32, FILE + (1 << 48));
            }
            let parsed = parse_mft_file(&base.buf, FILE, 1000, &mut source).unwrap();
            assert_eq!(parsed.file_name, utf16("VERYLO~1.VHD"));
            assert_eq!(parsed.size_bytes, 0);
        }
    }

    #[test]
    fn p3_size_of_a_file_with_very_many_names_is_found() {
        let mut list: Vec<u8> = (0..40).flat_map(|i| list_entry(0x30, 0, 200 + i)).collect();
        list.extend(list_entry(0x80, 0, 300));
        let mut base = SyntheticMftBuilder::new(1024, 0x0001);
        base.add_standard_info(1, 2, 3, 0x20);
        write_attribute_list(&mut base, &list, false);
        base.finalize_without_usa();
        let mut source = FakeSource {
            clusters: list,
            ..Default::default()
        };
        for i in 0..40 {
            let name = extension(FILE, |b| b.add_file_name(5, 0, 0, 1, &utf16("a.txt")));
            source.records.insert(200 + i, name);
        }
        source.records.insert(
            300,
            extension(FILE, |b| {
                b.add_non_resident_data(0, 8192, 7000, &[], 0, 0, 0)
            }),
        );
        let parsed = parse_mft_file(&base.buf, FILE, 1000, &mut source).unwrap();
        assert_eq!(parsed.file_name, utf16("a.txt"));
        assert_eq!(parsed.size_bytes, 7000);
        assert_eq!(source.reads, 1 + MAX_NAME_RECORDS_READ + 1, "still limited");
    }

    #[test]
    fn p3_file_whose_only_name_is_elsewhere_is_found() {
        let mut base = SyntheticMftBuilder::new(1024, 0x0001);
        base.add_standard_info(1, 2, 3, 0x20);
        write_attribute_list(&mut base, &list_entry(0x30, 0, 200), true);
        base.add_resident_data(b"x", &[]);
        base.finalize_without_usa();
        let mut source = FakeSource::default();
        source.records.insert(
            200,
            extension(FILE, |b| b.add_file_name(5, 0, 0, 3, &utf16("a.txt"))),
        );
        assert!(parse_mft_attributes(&base.buf).is_none());
        let parsed = parse_mft_file(&base.buf, FILE, 1000, &mut source).unwrap();
        assert_eq!(parsed.file_name, utf16("a.txt"));
        assert_eq!(parsed.size_bytes, 1);
    }

    #[test]
    fn p3_nothing_is_read_for_records_that_are_complete_or_have_a_damaged_list() {
        let mut complete = SyntheticMftBuilder::new(1024, 0x0001);
        complete.add_standard_info(1, 2, 3, 0x20);
        write_attribute_list(&mut complete, &list_entry(0x30, 0, 200), true);
        complete.add_file_name(5, 0, 0, 1, &utf16("a.txt"));
        complete.add_resident_data(b"x", &[]);
        complete.finalize_without_usa();
        let mut source = FakeSource::default();
        assert!(parse_mft_file(&complete.buf, FILE, 1000, &mut source).is_some());

        let mut damaged = SyntheticMftBuilder::new(1024, 0x0001);
        damaged.add_standard_info(1, 2, 3, 0x20);
        write_attribute_list(&mut damaged, &[0x80, 0, 0, 0, 0, 0, 0, 0].repeat(4), true);
        damaged.add_file_name(5, 10, 9, 1, &utf16("b.txt"));
        damaged.finalize_without_usa();
        let parsed = parse_mft_file(&damaged.buf, FILE, 1000, &mut source).unwrap();
        assert_eq!(parsed.size_bytes, 9);
        assert_eq!(source.reads, 0);
    }
}
