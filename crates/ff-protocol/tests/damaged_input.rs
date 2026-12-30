//! Whatever arrives on a pipe or lies in shared memory, the decoders neither panic nor return
//! something that reaches past what was sent.

use std::collections::BTreeMap;

use ff_protocol::commands::*;
use ff_protocol::records::*;
use ff_protocol::snapshot_format::{
    SnapshotDirectory, SnapshotDirectoryEntry, parse_snapshot, serialize_snapshot,
};
use ff_protocol::storage_snapshot::{
    StorageSnapshotNodeWire, StorageSnapshotPayload, parse_storage_snapshot,
    serialize_storage_snapshot,
};
use ff_protocol::ui_protocol::*;
use ff_protocol::version::ProtocolVersion;

/// Pseudo-random numbers that are the same in every run (xorshift64*).
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % limit
    }

    /// A copy with a few changed places, or cut off, or both.
    fn damaged(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut bytes = bytes.to_vec();
        for _ in 0..self.below(5) {
            let at = self.below(bytes.len());
            let end = (at + 1 + self.below(8)).min(bytes.len());
            match self.below(3) {
                0 => bytes[at] ^= 1 << self.below(8),
                1 => bytes[at..end].fill(0xFF),
                _ => bytes[at] = self.below(256) as u8,
            }
        }
        if self.below(3) == 0 {
            bytes.truncate(self.below(bytes.len() + 1));
        }
        bytes
    }
}

fn utf16(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

#[test]
fn damaged_snapshots_are_refused_or_stay_in_bounds() {
    let entry = |name: &str| SnapshotDirectoryEntry {
        name: utf16(name),
        ..Default::default()
    };
    let directory = SnapshotDirectory {
        entries: vec![entry("a.txt"), entry("folder"), entry("long name.pdf")],
        ..Default::default()
    };
    let folders = serialize_snapshot(&BTreeMap::from([
        (utf16(r"C:\One"), directory.clone()),
        (utf16(r"C:\Two"), directory),
    ]))
    .unwrap();
    assert!(parse_snapshot(&folders).is_some());

    let node = |parent_idx, name_offset, name_len| StorageSnapshotNodeWire {
        parent_idx,
        name_offset,
        name_len,
        ..StorageSnapshotNodeWire::from_le_bytes([0; StorageSnapshotNodeWire::WIRE_SIZE])
    };
    let storage = serialize_storage_snapshot(&StorageSnapshotPayload {
        root_path: utf16(r"C:\Root"),
        is_partial: false,
        nodes: vec![node(u32::MAX, 0, 4), node(0, 4, 8), node(1, 0, 4)],
        name_pool: utf16("Rootitem.dat"),
    })
    .unwrap();
    assert!(parse_storage_snapshot(&storage).is_some());

    let mut random = Random(0x9E37_79B9_7F4A_7C15);
    for _ in 0..60_000 {
        let bytes = random.damaged(&folders);
        if let Some(found) = parse_snapshot(&bytes) {
            let names: usize = found
                .values()
                .flat_map(|dir| &dir.entries)
                .map(|entry| entry.name.len())
                .sum();
            assert!(names * 2 <= bytes.len());
        }
        if let Some(found) = parse_storage_snapshot(&random.damaged(&storage)) {
            for node in &found.nodes {
                let end = node.name_offset as usize + usize::from(node.name_len);
                assert!(end <= found.name_pool.len());
            }
        }
    }
}

#[test]
fn damaged_messages_never_panic() {
    let request = serialize_indexed_search_request(&IndexedSearchRequest {
        request_id: 123,
        scope: 1,
        sort_field: 6,
        descending: true,
        max_results: 500,
        query: utf16("*.rs"),
        scope_path: utf16(r"D:\Src"),
    })
    .unwrap();
    let response = IndexedSearchResponse {
        request_id: 9,
        status: IndexedSearchStatus::Completed,
        truncated: false,
        candidates: ["a.txt", "folder"]
            .map(|name| IndexedSearchCandidate {
                name: utf16(name),
                folder: utf16(r"C:\One"),
                ..Default::default()
            })
            .to_vec(),
    };
    macro_rules! batch {
        ($serialize:ident, $record:ident, $fixed:ident) => {{
            let record = $record {
                fixed: $fixed {
                    file_name_length_chars: 5,
                    ..Default::default()
                },
                file_name: utf16("a.txt"),
            };
            let (bytes, count) = $serialize(&[record.clone(), record]);
            assert_eq!(count, 2);
            bytes
        }};
    }
    let mut seeds = vec![
        request,
        serialize_indexed_search_response(&response).unwrap().0,
        serialize_indexed_search_response_v2(&response).unwrap().0,
        serialize_storage_snapshot_ready(&StorageSnapshotReady {
            request_id: 9,
            status: StorageSnapshotStatus::Ready,
            payload_bytes: 4096,
            section_name: utf16(r"Local\Section"),
        })
        .unwrap(),
        batch!(serialize_mft_batch, MftRecordV1, MftRecordFixedV1),
        batch!(serialize_mft_batch_v2, MftRecordV2, MftRecordFixedV2),
        batch!(serialize_usn_delta_batch, UsnDeltaV1, UsnDeltaFixedV1),
        batch!(serialize_usn_delta_v2_batch, UsnDeltaV2, UsnDeltaFixedV2),
        batch!(serialize_usn_delta_v3_batch, UsnDeltaV3, UsnDeltaFixedV3),
    ];
    for length in [1, 2, 4, 8, 12, 16, 20, 24, 32, 40, 48, 64, 96, 200] {
        seeds.push(vec![0; length]);
        seeds.push(vec![1; length]);
        // Little-endian counts and lengths of one.
        seeds.push((0..length).map(|i| u8::from(i % 4 == 0)).collect());
    }
    let mut random = Random(0xD1B5_4A32_D192_ED03);
    macro_rules! decode_all {
        ($bytes:expr, $($message:ident),+ $(,)?) => { $( let _ = $message::decode($bytes); )+ };
    }
    // How often the decoders with lists in them have accepted their input.
    let mut accepted = [0usize; 8];
    for round in 0..120_000 {
        let bytes = random.damaged(&seeds[round % seeds.len()]);
        decode_all!(
            &bytes,
            HandshakeRequest,
            HandshakeAckPayload,
            HandshakeRejectPayload,
            IncompatibleVersionPayload,
            VolumeList,
            StartVolumeScanRequest,
            StopVolumeScanRequest,
            OpenUsnJournalRequest,
            UsnJournalOpenedPayload,
            ScanRecordBatchHeader,
            ScanRecordBatchV2Header,
            JournalRecordBatchHeader,
            JournalRecordBatchV2Header,
            ProtocolVersion,
            SubscribeAckPayload,
            RequestDirectoryPayload,
            DirectoryErrorPayload,
            NewGenerationPayload,
            EngineStatusPayload,
            ForgetUnavailableVolumePayload,
            ForgetUnavailableVolumeResultPayload,
            RequestFolderAggregatePayload,
            FolderAggregateResultPayload,
            FolderAggregateResultV2Payload,
            SetIndexingPausedPayload,
            CancelIndexedSearchPayload,
            ReleaseDirectoryWatchesAckPayload,
        );
        let _ = decode_unavailable_volumes(&bytes);
        let _ = decode_volume_status(&bytes);
        let _ = parse_indexed_search_request(&bytes);
        let found = parse_indexed_search_response(&bytes);
        accepted[0] += usize::from(found.is_some_and(|r| !r.candidates.is_empty()));
        let found = parse_indexed_search_response_v2(&bytes);
        accepted[1] += usize::from(found.is_some_and(|r| !r.candidates.is_empty()));
        let _ = parse_release_directory_watches_request(&bytes);
        let _ = parse_request_storage_snapshot(&bytes);
        let found = parse_storage_snapshot_ready(&bytes);
        accepted[2] += usize::from(found.is_some_and(|r| !r.section_name.is_empty()));
        for count in [0, 1, 2, u32::MAX] {
            let found = parse_mft_batch(&bytes, count);
            accepted[3] += usize::from(count == 2 && found.is_some());
            let found = parse_mft_batch_v2(&bytes, count);
            accepted[4] += usize::from(count == 2 && found.is_some());
            let found = parse_usn_delta_batch(&bytes, count);
            accepted[5] += usize::from(count == 2 && found.is_some());
            let found = parse_usn_delta_v2_batch(&bytes, count);
            accepted[6] += usize::from(count == 2 && found.is_some());
            let found = parse_usn_delta_v3_batch(&bytes, count);
            accepted[7] += usize::from(count == 2 && found.is_some());
        }
    }
    assert!(accepted.iter().all(|&n| n > 500), "accepted {accepted:?}");
}
