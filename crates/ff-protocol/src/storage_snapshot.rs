//! Compact shared-memory StorageSnapshot v1 format (`magic = 0x54534646`).

use bitflags::bitflags;

pub const K_STORAGE_SNAPSHOT_MAGIC: u32 = 0x5453_4646; // 'FFST'
pub const K_STORAGE_SNAPSHOT_VERSION: u32 = 1;
pub const K_STORAGE_SNAPSHOT_MAX_BYTES: u64 = 256 * 1024 * 1024;
pub const K_STORAGE_SNAPSHOT_MAX_NODES: u32 = 4_000_000;

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
    pub struct StorageSnapshotNodeFlags: u8 {
        const DIR = 1 << 0;
        const CLOUD_PLACEHOLDER = 1 << 1;
        const ALLOCATED_KNOWN = 1 << 2;
        const PARTIAL = 1 << 3;
        const SPARSE_OR_COMPRESSED = 1 << 4;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageSnapshotHeader {
    pub magic: u32,
    pub version: u32,
    pub node_count: u32,
    pub name_pool_chars: u32,
    pub root_path_chars: u32,
    pub flags: u32,
    pub payload_bytes: u64,
}

impl StorageSnapshotHeader {
    pub const WIRE_SIZE: usize = 32;

    #[must_use]
    pub fn from_le_bytes(bytes: [u8; Self::WIRE_SIZE]) -> Self {
        Self {
            magic: u32::from_le_bytes(bytes[0..4].try_into().unwrap_or([0; 4])),
            version: u32::from_le_bytes(bytes[4..8].try_into().unwrap_or([0; 4])),
            node_count: u32::from_le_bytes(bytes[8..12].try_into().unwrap_or([0; 4])),
            name_pool_chars: u32::from_le_bytes(bytes[12..16].try_into().unwrap_or([0; 4])),
            root_path_chars: u32::from_le_bytes(bytes[16..20].try_into().unwrap_or([0; 4])),
            flags: u32::from_le_bytes(bytes[20..24].try_into().unwrap_or([0; 4])),
            payload_bytes: u64::from_le_bytes(bytes[24..32].try_into().unwrap_or([0; 8])),
        }
    }

    #[must_use]
    pub fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        let mut out = [0u8; Self::WIRE_SIZE];
        out[0..4].copy_from_slice(&self.magic.to_le_bytes());
        out[4..8].copy_from_slice(&self.version.to_le_bytes());
        out[8..12].copy_from_slice(&self.node_count.to_le_bytes());
        out[12..16].copy_from_slice(&self.name_pool_chars.to_le_bytes());
        out[16..20].copy_from_slice(&self.root_path_chars.to_le_bytes());
        out[20..24].copy_from_slice(&self.flags.to_le_bytes());
        out[24..32].copy_from_slice(&self.payload_bytes.to_le_bytes());
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StorageSnapshotNodeWire {
    pub parent_idx: u32,
    pub name_offset: u32,
    pub name_len: u16,
    pub flags: u8,
    pub reserved: u8,
    pub logical_bytes: u64,
    pub allocated_bytes: u64,
    pub modified_time: u64,
}

impl StorageSnapshotNodeWire {
    pub const WIRE_SIZE: usize = 36;

    #[must_use]
    pub fn from_le_bytes(bytes: [u8; Self::WIRE_SIZE]) -> Self {
        Self {
            parent_idx: u32::from_le_bytes(bytes[0..4].try_into().unwrap_or([0; 4])),
            name_offset: u32::from_le_bytes(bytes[4..8].try_into().unwrap_or([0; 4])),
            name_len: u16::from_le_bytes([bytes[8], bytes[9]]),
            flags: bytes[10],
            reserved: bytes[11],
            logical_bytes: u64::from_le_bytes(bytes[12..20].try_into().unwrap_or([0; 8])),
            allocated_bytes: u64::from_le_bytes(bytes[20..28].try_into().unwrap_or([0; 8])),
            modified_time: u64::from_le_bytes(bytes[28..36].try_into().unwrap_or([0; 8])),
        }
    }

    #[must_use]
    pub fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        let mut out = [0u8; Self::WIRE_SIZE];
        out[0..4].copy_from_slice(&self.parent_idx.to_le_bytes());
        out[4..8].copy_from_slice(&self.name_offset.to_le_bytes());
        out[8..10].copy_from_slice(&self.name_len.to_le_bytes());
        out[10] = self.flags;
        out[11] = self.reserved;
        out[12..20].copy_from_slice(&self.logical_bytes.to_le_bytes());
        out[20..28].copy_from_slice(&self.allocated_bytes.to_le_bytes());
        out[28..36].copy_from_slice(&self.modified_time.to_le_bytes());
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StorageSnapshotPayload {
    pub root_path: Vec<u16>,
    pub is_partial: bool,
    pub nodes: Vec<StorageSnapshotNodeWire>,
    pub name_pool: Vec<u16>,
}

/// Computes the exact byte size of a `StorageSnapshotPayload`, returning `None`
/// on `u64` overflow or if the result exceeds [`K_STORAGE_SNAPSHOT_MAX_BYTES`].
#[must_use]
pub const fn compute_storage_snapshot_byte_size(
    root_path_chars: usize,
    node_count: usize,
    name_pool_chars: usize,
) -> Option<u64> {
    let header_bytes = StorageSnapshotHeader::WIRE_SIZE as u64;
    let Some(root_bytes) = (root_path_chars as u64).checked_mul(2) else {
        return None;
    };
    let Some(nodes_bytes) =
        (node_count as u64).checked_mul(StorageSnapshotNodeWire::WIRE_SIZE as u64)
    else {
        return None;
    };
    let Some(pool_bytes) = (name_pool_chars as u64).checked_mul(2) else {
        return None;
    };
    let Some(a) = header_bytes.checked_add(root_bytes) else {
        return None;
    };
    let Some(b) = a.checked_add(nodes_bytes) else {
        return None;
    };
    let Some(total) = b.checked_add(pool_bytes) else {
        return None;
    };
    if total > K_STORAGE_SNAPSHOT_MAX_BYTES {
        return None;
    }
    Some(total)
}

#[inline]
fn write_u16_le_slice(dst: &mut [u8], units: &[u16]) {
    debug_assert_eq!(dst.len(), units.len() * 2);
    for (chunk, &unit) in dst.as_chunks_mut::<2>().0.iter_mut().zip(units) {
        *chunk = unit.to_le_bytes();
    }
}

#[must_use]
pub fn serialize_storage_snapshot_into(data: &StorageSnapshotPayload, dst: &mut [u8]) -> bool {
    if data.nodes.len() > K_STORAGE_SNAPSHOT_MAX_NODES as usize {
        return false;
    }
    let Ok(node_count) = u32::try_from(data.nodes.len()) else {
        return false;
    };
    let Ok(name_pool_chars) = u32::try_from(data.name_pool.len()) else {
        return false;
    };
    let Ok(root_path_chars) = u32::try_from(data.root_path.len()) else {
        return false;
    };
    let Some(total_bytes) = compute_storage_snapshot_byte_size(
        data.root_path.len(),
        data.nodes.len(),
        data.name_pool.len(),
    ) else {
        return false;
    };
    if total_bytes > dst.len() as u64 {
        return false;
    }

    let hdr = StorageSnapshotHeader {
        magic: K_STORAGE_SNAPSHOT_MAGIC,
        version: K_STORAGE_SNAPSHOT_VERSION,
        node_count,
        name_pool_chars,
        root_path_chars,
        flags: u32::from(data.is_partial),
        payload_bytes: total_bytes,
    };

    let mut offset = 0usize;
    let hdr_bytes = hdr.to_le_bytes();
    dst[offset..offset + StorageSnapshotHeader::WIRE_SIZE].copy_from_slice(&hdr_bytes);
    offset += StorageSnapshotHeader::WIRE_SIZE;

    let root_bytes = data.root_path.len() * 2;
    write_u16_le_slice(&mut dst[offset..offset + root_bytes], &data.root_path);
    offset += root_bytes;

    let nodes_bytes = data.nodes.len() * StorageSnapshotNodeWire::WIRE_SIZE;
    for (slot, node) in dst[offset..offset + nodes_bytes]
        .as_chunks_mut::<{ StorageSnapshotNodeWire::WIRE_SIZE }>()
        .0
        .iter_mut()
        .zip(&data.nodes)
    {
        *slot = node.to_le_bytes();
    }
    offset += nodes_bytes;

    let pool_bytes = data.name_pool.len() * 2;
    write_u16_le_slice(&mut dst[offset..offset + pool_bytes], &data.name_pool);
    offset += pool_bytes;

    offset as u64 == total_bytes
}

#[must_use]
pub fn serialize_storage_snapshot(data: &StorageSnapshotPayload) -> Option<Vec<u8>> {
    let total_bytes = compute_storage_snapshot_byte_size(
        data.root_path.len(),
        data.nodes.len(),
        data.name_pool.len(),
    )?;
    let total_usize = usize::try_from(total_bytes).ok()?;
    let mut buf = vec![0u8; total_usize];
    if !serialize_storage_snapshot_into(data, &mut buf) {
        return None;
    }
    Some(buf)
}

#[must_use]
pub fn parse_storage_snapshot(src: &[u8]) -> Option<StorageSnapshotPayload> {
    let hdr_slice = src.get(..StorageSnapshotHeader::WIRE_SIZE)?;
    let hdr_arr: [u8; StorageSnapshotHeader::WIRE_SIZE] = hdr_slice.try_into().ok()?;
    let hdr = StorageSnapshotHeader::from_le_bytes(hdr_arr);

    if hdr.magic != K_STORAGE_SNAPSHOT_MAGIC
        || hdr.version != K_STORAGE_SNAPSHOT_VERSION
        || hdr.node_count > K_STORAGE_SNAPSHOT_MAX_NODES
    {
        return None;
    }

    let expected_bytes = compute_storage_snapshot_byte_size(
        hdr.root_path_chars as usize,
        hdr.node_count as usize,
        hdr.name_pool_chars as usize,
    )?;
    if expected_bytes != hdr.payload_bytes || expected_bytes > src.len() as u64 {
        return None;
    }

    let mut offset = StorageSnapshotHeader::WIRE_SIZE;

    let root_bytes_len = (hdr.root_path_chars as usize).checked_mul(2)?;
    let root_end = offset.checked_add(root_bytes_len)?;
    let root_slice = src.get(offset..root_end)?;
    let mut root_path = Vec::with_capacity(hdr.root_path_chars as usize);
    root_path.extend(
        root_slice
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&chunk| u16::from_le_bytes(chunk)),
    );
    offset = root_end;

    let nodes_bytes_len =
        (hdr.node_count as usize).checked_mul(StorageSnapshotNodeWire::WIRE_SIZE)?;
    let nodes_end = offset.checked_add(nodes_bytes_len)?;
    let nodes_slice = src.get(offset..nodes_end)?;
    let mut nodes = Vec::with_capacity(hdr.node_count as usize);
    for (i, &arr) in nodes_slice
        .as_chunks::<{ StorageSnapshotNodeWire::WIRE_SIZE }>()
        .0
        .iter()
        .enumerate()
    {
        let node = StorageSnapshotNodeWire::from_le_bytes(arr);
        if i > 0 && node.parent_idx != u32::MAX && node.parent_idx >= hdr.node_count {
            return None;
        }
        let name_end = (node.name_offset as u64).checked_add(node.name_len as u64)?;
        if name_end > hdr.name_pool_chars as u64 {
            return None;
        }
        nodes.push(node);
    }
    offset = nodes_end;

    let pool_bytes_len = (hdr.name_pool_chars as usize).checked_mul(2)?;
    let pool_end = offset.checked_add(pool_bytes_len)?;
    let pool_slice = src.get(offset..pool_end)?;
    let mut name_pool = Vec::with_capacity(hdr.name_pool_chars as usize);
    name_pool.extend(
        pool_slice
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&chunk| u16::from_le_bytes(chunk)),
    );

    Some(StorageSnapshotPayload {
        root_path,
        is_partial: (hdr.flags & 1) != 0,
        nodes,
        name_pool,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_fail_closed_rejections() {
        assert_eq!(StorageSnapshotHeader::WIRE_SIZE, 32);
        assert_eq!(StorageSnapshotNodeWire::WIRE_SIZE, 36);

        let mut name_pool = Vec::new();
        let mut append_name = |s: &str| -> (u32, u16) {
            let off = name_pool.len() as u32;
            let units: Vec<u16> = s.encode_utf16().collect();
            let len = units.len() as u16;
            name_pool.extend_from_slice(&units);
            (off, len)
        };
        let (root_off, root_len) = append_name("Work");
        let (sub_off, sub_len) = append_name("Sub");
        let (file_off, file_len) = append_name("movie.mkv");

        let payload = StorageSnapshotPayload {
            root_path: r"C:\Work".encode_utf16().collect(),
            is_partial: true,
            nodes: vec![
                StorageSnapshotNodeWire {
                    parent_idx: u32::MAX,
                    name_offset: root_off,
                    name_len: root_len,
                    flags: StorageSnapshotNodeFlags::DIR.bits(),
                    reserved: 0,
                    logical_bytes: 0,
                    allocated_bytes: 0,
                    modified_time: 1000,
                },
                StorageSnapshotNodeWire {
                    parent_idx: 0,
                    name_offset: sub_off,
                    name_len: sub_len,
                    flags: StorageSnapshotNodeFlags::DIR.bits(),
                    reserved: 0,
                    logical_bytes: 0,
                    allocated_bytes: 0,
                    modified_time: 2000,
                },
                StorageSnapshotNodeWire {
                    parent_idx: 1,
                    name_offset: file_off,
                    name_len: file_len,
                    flags: (StorageSnapshotNodeFlags::ALLOCATED_KNOWN
                        | StorageSnapshotNodeFlags::SPARSE_OR_COMPRESSED)
                        .bits(),
                    reserved: 0,
                    logical_bytes: 500_000,
                    allocated_bytes: 131_072,
                    modified_time: 3000,
                },
            ],
            name_pool,
        };

        let total = compute_storage_snapshot_byte_size(
            payload.root_path.len(),
            payload.nodes.len(),
            payload.name_pool.len(),
        )
        .unwrap() as usize;
        let mut buf = vec![0u8; total];
        assert!(!serialize_storage_snapshot_into(
            &payload,
            &mut buf[..total - 1]
        ));
        assert!(serialize_storage_snapshot_into(&payload, &mut buf));

        let parsed = parse_storage_snapshot(&buf).unwrap();
        assert_eq!(parsed, payload);

        // Truncated
        assert!(parse_storage_snapshot(&buf[..StorageSnapshotHeader::WIRE_SIZE - 1]).is_none());
        assert!(parse_storage_snapshot(&buf[..buf.len() - 1]).is_none());

        // Bad magic
        let mut bad = buf.clone();
        bad[0] ^= 1;
        assert!(parse_storage_snapshot(&bad).is_none());

        // Bad version
        let mut bad = buf.clone();
        bad[4..8].copy_from_slice(&(K_STORAGE_SNAPSHOT_VERSION + 1).to_le_bytes());
        assert!(parse_storage_snapshot(&bad).is_none());

        // payload_bytes mismatch
        let mut bad = buf.clone();
        bad[24..32].copy_from_slice(&(total as u64 + 1).to_le_bytes());
        assert!(parse_storage_snapshot(&bad).is_none());

        // Out of range parent_idx
        let nodes_base = StorageSnapshotHeader::WIRE_SIZE + payload.root_path.len() * 2;
        let mut bad = buf.clone();
        let mut bad_node = payload.nodes[1];
        bad_node.parent_idx = payload.nodes.len() as u32;
        bad[nodes_base + StorageSnapshotNodeWire::WIRE_SIZE
            ..nodes_base + 2 * StorageSnapshotNodeWire::WIRE_SIZE]
            .copy_from_slice(&bad_node.to_le_bytes());
        assert!(parse_storage_snapshot(&bad).is_none());

        // Out of range name_offset + name_len (including u32::MAX wrap)
        let mut bad = buf.clone();
        let mut bad_slice = payload.nodes[2];
        bad_slice.name_offset = u32::MAX;
        bad_slice.name_len = 4;
        bad[nodes_base + 2 * StorageSnapshotNodeWire::WIRE_SIZE
            ..nodes_base + 3 * StorageSnapshotNodeWire::WIRE_SIZE]
            .copy_from_slice(&bad_slice.to_le_bytes());
        assert!(parse_storage_snapshot(&bad).is_none());
    }
}
