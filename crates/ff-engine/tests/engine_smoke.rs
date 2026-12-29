//! Tier 2 milestone smoke tests for `ff-engine`.
//!
//! Ports all 4 Tier 2 smoke suites from `tests/tier2/MilestoneSmokeTests.cpp`
//! (`smoke_sqlite_wal_pipeline`, `smoke_ipc_named_pipe`, `smoke_snapshot_section`,
//! and `smoke_uiserver_degraded_e2e`), plus concurrency, restart, eviction,
//! sentinel, and maintenance checks.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering, fence};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use ff_engine::background_crawler::BackgroundVolumeCrawler;
use ff_engine::degraded_enumerator::{EnumerationStatus, enumerate_directory_degraded_str};
use ff_engine::directory_watcher::DirectoryWatcher;
use ff_engine::index_pipeline::{IndexPipeline, SearchPhase, SearchTestHooks, SearchTimings};
use ff_engine::privileged_connection::PrivilegedConnection;
use ff_engine::snapshot_publisher::{
    K_FIRST_GENERATION, K_MAX_RETAINED_PREVIOUS_MAPPINGS, SnapshotPublisher,
};
use ff_engine::ui_server::UiServer;
use ff_engine::volume_session_manager::VolumeSessionManager;
use ff_indexstore::identity::{FileId, VolumeKey, VolumeRowId};
use ff_ipc::handle::OwnedHandle;
use ff_ipc::pipe_framing::{FrameReadStatus, PipeFraming, ReceivedFrame};
use ff_ipc::pipe_listener::PipeListener;
use ff_protocol::commands::{
    HandshakeAckPayload, HandshakeRequest, MessageType, ScanCompletePayload,
    ScanRecordBatchV2Header, VolumeId,
};
use ff_protocol::frame::{
    FRAME_HEADER_SIZE, FrameHeader, FrameValidation, K_CURRENT_STRUCT_VERSION, K_MAX_FRAME_SIZE,
    validate_frame, validate_ui_frame,
};
use ff_protocol::records::{
    K_USN_FIELD_ALLOCATED_SIZE_BYTES, K_USN_FIELD_MASK_V2, MftRecordFixedV2, MftRecordV2,
    UsnDeltaFixedV2, UsnDeltaV2, parse_mft_batch_v2,
};
use ff_protocol::settings::{DirectoryRule, VolumeSetting};
use ff_protocol::snapshot_format::{
    DirectoryEnumerationStatus, PooledSnapshotDirectory, PooledSnapshotDirectoryBuilder,
    SnapshotDirectory, SnapshotSharedHeader, is_snapshot_format_compatible, parse_snapshot,
};
use ff_protocol::storage_snapshot::{
    K_STORAGE_SNAPSHOT_MAX_BYTES, StorageSnapshotNodeFlags, StorageSnapshotPayload,
    parse_storage_snapshot,
};
use ff_protocol::ui_protocol::{
    CancelIndexedSearchPayload, FolderAggregateResultV2Payload, FolderAggregateStatus,
    IndexedSearchRequest, IndexedSearchResponse, IndexedSearchStatus,
    K_MAX_INDEXED_SEARCH_RESULT_COUNT, NewGenerationPayload, ReleaseDirectoryWatchesAckPayload,
    RequestDirectoryPayload, RequestFolderAggregatePayload, RequestStorageSnapshot,
    StorageSnapshotReady, StorageSnapshotStatus, SubscribeAckPayload, UiMessageType,
    parse_indexed_search_response_v2, parse_storage_snapshot_ready,
    serialize_indexed_search_request, serialize_release_directory_watches_request,
    serialize_request_storage_snapshot,
};
use ff_protocol::version::K_CURRENT_PROTOCOL_VERSION;
use ff_protocol::windows_path::windows_path_equal_u16;
use ff_setup::security_descriptors::build_current_user_pipe_security_descriptor;
use tempfile::TempDir;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, GetLastError,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FlushFileBuffers, OPEN_EXISTING, WriteFile,
};
use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Memory::{
    FILE_MAP_READ, MEMORY_BASIC_INFORMATION, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile,
    VirtualQuery,
};
use windows_sys::Win32::System::Pipes::DisconnectNamedPipe;
use windows_sys::Win32::System::Threading::GetCurrentProcessId;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn ProcessIdToSessionId(dw_process_id: u32, p_session_id: *mut u32) -> i32;
}

const K_FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const K_FILE_ATTRIBUTE_ARCHIVE: u32 = 0x0000_0020;
const K_ATTR_COMPRESSED: u32 = 0x0000_0800;
const K_ATTR_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;

static UNIQUE_SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_token(tag: &str) -> String {
    let seq = UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{tag}_{}_{seq}", std::process::id())
}

fn current_session_id() -> u32 {
    let mut session_id = 0u32;
    // SAFETY: `GetCurrentProcessId` takes no parameters and `session_id` is stack-allocated.
    let ok = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session_id) };
    assert_ne!(ok, 0, "ProcessIdToSessionId failed");
    session_id
}

fn to_u16(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn to_wide_nul(s: &str) -> Vec<u16> {
    let mut wide: Vec<u16> = s.encode_utf16().collect();
    wide.push(0);
    wide
}

fn make_mft_v2(
    frn: u64,
    parent_frn: u64,
    name: &str,
    size_bytes: u64,
    alloc_bytes: u64,
    attrs: u32,
) -> MftRecordV2 {
    let file_name = to_u16(name);
    MftRecordV2 {
        fixed: MftRecordFixedV2 {
            file_reference_number: frn,
            parent_file_reference_number: parent_frn,
            creation_time: 100,
            last_modified_time: 200,
            last_access_time: 300,
            size_bytes,
            allocated_size_bytes: alloc_bytes,
            file_attributes: attrs,
            file_name_length_chars: file_name.len() as u16,
        },
        file_name,
    }
}

fn serialize_mft_batch_v2(records: &[MftRecordV2]) -> Vec<u8> {
    let mut out = Vec::new();
    for rec in records {
        out.extend_from_slice(&rec.fixed.to_le_bytes());
        for &unit in &rec.file_name {
            out.extend_from_slice(&unit.to_le_bytes());
        }
    }
    out
}

fn connect_pipe_client(pipe_name: &str) -> OwnedHandle {
    let wide = to_wide_nul(pipe_name);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        // SAFETY: `wide` is NUL-terminated UTF-16 and arguments follow Win32 `CreateFileW`.
        let raw = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        // SAFETY: `CreateFileW` returned a newly opened handle or `INVALID_HANDLE_VALUE`.
        if let Some(handle) = unsafe { OwnedHandle::from_raw(raw) } {
            return handle;
        }
        assert!(
            Instant::now() < deadline,
            "timed out connecting to pipe {pipe_name}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn read_mapped_snapshot_section(
    section_name: &str,
    expected_generation: u64,
) -> Option<BTreeMap<Vec<u16>, SnapshotDirectory>> {
    if expected_generation == 0 {
        return None;
    }
    let wide = to_wide_nul(section_name);
    // SAFETY: `wide` is NUL-terminated UTF-16 section name.
    let mapping = unsafe { OpenFileMappingW(FILE_MAP_READ, 0, wide.as_ptr()) };
    if mapping.is_null() {
        return None;
    }

    // SAFETY: `mapping` is a valid open file-mapping handle.
    let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0) };
    if view.Value.is_null() {
        // SAFETY: `mapping` is an open handle owned by this function.
        unsafe {
            let _ = CloseHandle(mapping);
        }
        return None;
    }

    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: `view.Value` is a valid mapped view address and `mbi` is stack-allocated.
    let queried = unsafe {
        VirtualQuery(
            view.Value,
            &raw mut mbi,
            size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    } == size_of::<MEMORY_BASIC_INFORMATION>();

    let mut parsed = None;
    if queried && mbi.RegionSize >= SnapshotSharedHeader::WIRE_SIZE {
        // SAFETY: `view.Value` is mapped read-only for `mbi.RegionSize >= WIRE_SIZE` bytes.
        let base_slice =
            unsafe { std::slice::from_raw_parts(view.Value.cast::<u8>(), mbi.RegionSize) };
        let header_arr: [u8; SnapshotSharedHeader::WIRE_SIZE] = base_slice
            [..SnapshotSharedHeader::WIRE_SIZE]
            .try_into()
            .ok()?;
        let header = SnapshotSharedHeader::from_le_bytes(header_arr);
        fence(Ordering::Acquire);
        if is_snapshot_format_compatible(header.format_version)
            && header.generation != 0
            && header.generation == expected_generation
            && header.payload_size_bytes <= u64::MAX - SnapshotSharedHeader::WIRE_SIZE as u64
        {
            let total = (SnapshotSharedHeader::WIRE_SIZE as u64) + header.payload_size_bytes;
            if total <= mbi.RegionSize as u64 {
                let end = usize::try_from(total).ok()?;
                parsed = parse_snapshot(&base_slice[SnapshotSharedHeader::WIRE_SIZE..end]);
            }
        }
    }

    // SAFETY: `view` and `mapping` are valid open objects owned by this function.
    unsafe {
        let _ = UnmapViewOfFile(view);
        let _ = CloseHandle(mapping);
    }
    parsed
}

fn mapped_section_exists(section_name: &str) -> bool {
    let wide = to_wide_nul(section_name);
    // SAFETY: `wide` is NUL-terminated UTF-16 section name.
    let mapping = unsafe { OpenFileMappingW(FILE_MAP_READ, 0, wide.as_ptr()) };
    if mapping.is_null() {
        return false;
    }
    // SAFETY: `mapping` is a valid open handle owned by this function.
    unsafe {
        let _ = CloseHandle(mapping);
    }
    true
}

fn read_mapped_storage_snapshot_section(
    section_name: &str,
    expected_payload_bytes: u64,
) -> Option<StorageSnapshotPayload> {
    if expected_payload_bytes == 0 || expected_payload_bytes > K_STORAGE_SNAPSHOT_MAX_BYTES {
        return None;
    }
    let size = usize::try_from(expected_payload_bytes).ok()?;
    let wide = to_wide_nul(section_name);
    // SAFETY: `wide` is NUL-terminated UTF-16 section name.
    let mapping = unsafe { OpenFileMappingW(FILE_MAP_READ, 0, wide.as_ptr()) };
    if mapping.is_null() {
        return None;
    }
    // SAFETY: `mapping` is valid and `size` fits within `K_STORAGE_SNAPSHOT_MAX_BYTES`.
    let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, size) };
    if view.Value.is_null() {
        // SAFETY: `mapping` is an open handle owned by this function.
        unsafe {
            let _ = CloseHandle(mapping);
        }
        return None;
    }

    // SAFETY: `view.Value` is mapped read-only for at least `size` bytes.
    let slice = unsafe { std::slice::from_raw_parts(view.Value.cast::<u8>(), size) };
    let parsed = parse_storage_snapshot(slice);

    // SAFETY: `view` and `mapping` are valid open objects owned by this function.
    unsafe {
        let _ = UnmapViewOfFile(view);
        let _ = CloseHandle(mapping);
    }
    parsed
}

fn read_ui_frame_checked(client: &OwnedHandle, deadline: Instant) -> ReceivedFrame {
    let (status, frame) = PipeFraming::read_frame_overlapped_detailed_with_validator(
        client,
        None,
        Some(deadline),
        validate_ui_frame,
    );
    assert_eq!(status, FrameReadStatus::Ok, "expected Ok UI frame read");
    frame.expect("frame present on Ok")
}

struct UiTestHarness {
    pipeline: Arc<IndexPipeline>,
    snapshot_publisher: Arc<SnapshotPublisher>,
    watcher: Arc<DirectoryWatcher>,
    _connection: Arc<PrivilegedConnection>,
    _volume_manager: Arc<VolumeSessionManager>,
    _crawler: Arc<BackgroundVolumeCrawler>,
    server: Arc<UiServer>,
    pipe_name: String,
}

impl UiTestHarness {
    fn start(tag: &str, pipeline: Arc<IndexPipeline>) -> Self {
        let session_id = current_session_id();
        let pipe_name = format!(r"\\.\pipe\FastFiles.SmokeUi.{tag}.{}", unique_token(tag));
        let snap_prefix = format!(r"Local\FastFiles.SmokeUiSnap.{tag}.{}", unique_token(tag));

        let snapshot_publisher = Arc::new(SnapshotPublisher::new());
        assert!(
            snapshot_publisher.start(session_id, Some(&snap_prefix)),
            "SnapshotPublisher::start failed"
        );

        let watcher = Arc::new(DirectoryWatcher::new());
        let connection = Arc::new(PrivilegedConnection::new());
        let volume_manager = Arc::new(VolumeSessionManager::new(
            Arc::clone(&connection),
            Arc::clone(&pipeline),
        ));
        let crawler = Arc::new(BackgroundVolumeCrawler::new(
            Arc::clone(&pipeline),
            Arc::clone(&volume_manager),
        ));
        let server = Arc::new(UiServer::new(
            Arc::clone(&pipeline),
            Arc::clone(&snapshot_publisher),
            Arc::clone(&watcher),
            Arc::clone(&volume_manager),
            Arc::clone(&crawler),
        ));
        assert!(
            server.start(session_id, Some(&pipe_name)),
            "UiServer::start failed"
        );

        Self {
            pipeline,
            snapshot_publisher,
            watcher,
            _connection: connection,
            _volume_manager: volume_manager,
            _crawler: crawler,
            server,
            pipe_name,
        }
    }

    fn shutdown(&self) {
        self.server.stop();
        self.watcher.unwatch_all();
        self.snapshot_publisher.stop();
        self.pipeline.close();
    }
}

impl Drop for UiTestHarness {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ---------------------------------------------------------------------------
// Suite 1: On-disk SQLite WAL + IndexPipeline persistence, cold search,
//          aggregates, reconcile, orphan resilience, BFS export, subtree search,
//          maintenance, and concurrent search/eviction/restart checks
// ---------------------------------------------------------------------------

#[test]
fn smoke_sqlite_wal_pipeline_persist_rebuild_cold_search_aggregate_reconcile_and_maintenance() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("index.db");
    let db_utf8 = db_path.to_string_lossy().into_owned();

    let vol_key = VolumeKey::new(
        [
            0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE,
            0xFF, 0x01,
        ],
        0x1234_5678,
    );

    let vol_id: VolumeRowId;
    {
        let pipeline = IndexPipeline::new();
        let mut integrity_failed = false;
        assert!(pipeline.open(&db_utf8, Some(&mut integrity_failed)));
        assert!(!integrity_failed);

        vol_id = pipeline.resolve_volume(&vol_key);
        assert_ne!(vol_id.0, 0);

        pipeline.set_volume_rules(
            vol_id,
            VolumeSetting {
                key: r"Z:\".to_owned(),
                enabled: true,
                rules: Vec::new(),
            },
        );

        // Initial MFT ingestion (D4 commit-before-project).
        assert!(pipeline.apply_mft_batch_v2(
            vol_id,
            &[
                make_mft_v2(5, 5, "Z:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
                make_mft_v2(10, 5, "Projects", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
                make_mft_v2(
                    11,
                    10,
                    "QuarterlyBudget.xlsx",
                    2048,
                    4096,
                    K_FILE_ATTRIBUTE_ARCHIVE,
                ),
                make_mft_v2(
                    12,
                    10,
                    "StaleRemovedFile.tmp",
                    512,
                    4096,
                    K_FILE_ATTRIBUTE_ARCHIVE,
                ),
            ],
        ));
        assert!(pipeline.mark_scan_complete(vol_id));

        // Resident folder aggregate on `Projects` (FRN 10).
        let resident_agg = pipeline
            .get_folder_aggregate(vol_id, FileId::from_ntfs(10))
            .expect("resident aggregate");
        assert_eq!(resident_agg.item_count, 2);
        assert_eq!(resident_agg.total_size_bytes, 2560);
        assert_eq!(resident_agg.total_allocated_size_bytes, 8192);
        assert!(resident_agg.complete);

        pipeline.close();
    }

    // Reopen on disk, rebuild, evict volume to force durable WAL StoreReadSession cold path.
    {
        let pipeline = IndexPipeline::new();
        let mut integrity_failed = false;
        assert!(pipeline.open(&db_utf8, Some(&mut integrity_failed)));
        assert!(!integrity_failed);

        pipeline.set_volume_rules(
            vol_id,
            VolumeSetting {
                key: r"Z:\".to_owned(),
                enabled: true,
                rules: Vec::new(),
            },
        );

        let mut rebuilt_volumes = 0usize;
        pipeline.rebuild_all(|id| {
            if id == vol_id {
                rebuilt_volumes += 1;
            }
        });
        assert_eq!(rebuilt_volumes, 1);

        // Unload from RAM projection to force real on-disk WAL StoreReadSession cold search & aggregate.
        pipeline.unload_volume_from_projection(vol_id);
        assert!(pipeline.is_volume_evicted(vol_id));

        let cold_agg = pipeline
            .get_folder_aggregate(vol_id, FileId::from_ntfs(10))
            .expect("cold WAL folder aggregate");
        assert_eq!(cold_agg.item_count, 2);
        assert_eq!(cold_agg.total_size_bytes, 2560);
        assert_eq!(cold_agg.total_allocated_size_bytes, 8192);
        assert!(cold_agg.complete);

        let req = IndexedSearchRequest {
            request_id: 1,
            scope: 3,      // AllIndexedLocations
            sort_field: 0, // Relevance
            descending: false,
            max_results: 50,
            query: to_u16("budget"),
            scope_path: Vec::new(),
        };

        let mut timings = SearchTimings::default();
        let resp = pipeline.search_indexed(&req, Some(&mut timings), None);
        assert_eq!(resp.status, IndexedSearchStatus::Completed);
        assert!(timings.cold_search_used);
        assert_eq!(resp.candidates.len(), 1);
        assert_eq!(resp.candidates[0].name, to_u16("QuarterlyBudget.xlsx"));
        assert!(resp.candidates[0].allocated_size_known);
        assert_eq!(resp.candidates[0].allocated_size_bytes, 4096);

        // Reconciliation pass observes root + Projects + QuarterlyBudget, omitting StaleRemovedFile.
        pipeline.begin_reconciliation_pass(vol_id);
        assert!(pipeline.apply_mft_batch_v2(
            vol_id,
            &[
                make_mft_v2(5, 5, "Z:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
                make_mft_v2(10, 5, "Projects", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
                make_mft_v2(
                    11,
                    10,
                    "QuarterlyBudget.xlsx",
                    2048,
                    4096,
                    K_FILE_ATTRIBUTE_ARCHIVE,
                ),
            ],
        ));
        assert_eq!(
            pipeline.finish_reconciliation_pass(vol_id),
            ff_engine::index_pipeline::ReconciliationPassOutcome::Completed
        );

        let stale_req = IndexedSearchRequest {
            request_id: 2,
            query: to_u16("StaleRemovedFile"),
            ..req.clone()
        };
        let stale_resp = pipeline.search_indexed(&stale_req, None, None);
        assert_eq!(stale_resp.status, IndexedSearchStatus::Completed);
        assert!(stale_resp.candidates.is_empty());

        // Aggregate reflects removal after reconciliation.
        let post_reconcile_agg = pipeline
            .get_folder_aggregate(vol_id, FileId::from_ntfs(10))
            .expect("post-reconcile aggregate");
        assert_eq!(post_reconcile_agg.item_count, 1);
        assert_eq!(post_reconcile_agg.total_size_bytes, 2048);

        // Idle store maintenance (checkpoint + optimize + vacuum check) leaves DB readable.
        pipeline.run_store_maintenance(true, 0, 0, None);
        let post_maint_resp = pipeline.search_indexed(
            &IndexedSearchRequest {
                request_id: 3,
                ..req
            },
            None,
            None,
        );
        assert_eq!(post_maint_resp.status, IndexedSearchStatus::Completed);
        assert_eq!(post_maint_resp.candidates.len(), 1);

        pipeline.close();
    }
}

#[test]
fn smoke_sqlite_wal_pipeline_orphan_frn_resilience_returns_valid_matches() {
    let tmp = TempDir::new().expect("tempdir");
    let db_utf8 = tmp.path().join("index.db").to_string_lossy().into_owned();

    let vol_key = VolumeKey::new(
        [
            0x21, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE,
            0xFF, 0x02,
        ],
        0x2233_4455,
    );

    let pipeline = IndexPipeline::new();
    let mut integrity_failed = false;
    assert!(pipeline.open(&db_utf8, Some(&mut integrity_failed)));
    assert!(!integrity_failed);

    let vol_id = pipeline.resolve_volume(&vol_key);
    assert_ne!(vol_id.0, 0);

    pipeline.set_volume_rules(
        vol_id,
        VolumeSetting {
            key: r"Z:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );

    // Valid subtree plus orphaned children whose parent FRNs do not exist.
    assert!(pipeline.apply_mft_batch_v2(
        vol_id,
        &[
            make_mft_v2(5, 5, "Z:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(10, 5, "ValidDir", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(
                11,
                10,
                "orphan_target_good1.txt",
                1024,
                4096,
                K_FILE_ATTRIBUTE_ARCHIVE,
            ),
            make_mft_v2(
                12,
                10,
                "orphan_target_good2.txt",
                2048,
                4096,
                K_FILE_ATTRIBUTE_ARCHIVE,
            ),
            make_mft_v2(
                200,
                999_999,
                "orphan_target_dangling.txt",
                512,
                4096,
                K_FILE_ATTRIBUTE_ARCHIVE,
            ),
            make_mft_v2(202, 888_888, "BrokenDir", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(
                201,
                202,
                "orphan_target_chain.txt",
                256,
                4096,
                K_FILE_ATTRIBUTE_ARCHIVE,
            ),
        ],
    ));
    assert!(pipeline.mark_scan_complete(vol_id));

    let req = IndexedSearchRequest {
        request_id: 1,
        scope: 3,      // AllIndexedLocations
        sort_field: 0, // Relevance
        descending: false,
        max_results: 50,
        query: to_u16("orphan_target"),
        scope_path: Vec::new(),
    };

    // Hot projection search MUST return Completed with all valid matches (never Unavailable).
    let hot_resp = pipeline.search_indexed(&req, None, None);
    assert_eq!(hot_resp.status, IndexedSearchStatus::Completed);
    assert_eq!(hot_resp.candidates.len(), 2);
    let saw_good1 = hot_resp
        .candidates
        .iter()
        .any(|c| c.name == to_u16("orphan_target_good1.txt"));
    let saw_good2 = hot_resp
        .candidates
        .iter()
        .any(|c| c.name == to_u16("orphan_target_good2.txt"));
    assert!(saw_good1);
    assert!(saw_good2);

    // Cold durable WAL search MUST also skip orphans and return Completed with valid matches.
    pipeline.unload_volume_from_projection(vol_id);
    assert!(pipeline.is_volume_evicted(vol_id));
    let mut cold_timings = SearchTimings::default();
    let cold_req = IndexedSearchRequest {
        request_id: 2,
        ..req
    };
    let cold_resp = pipeline.search_indexed(&cold_req, Some(&mut cold_timings), None);
    assert_eq!(cold_resp.status, IndexedSearchStatus::Completed);
    assert!(cold_timings.cold_search_used);
    assert_eq!(cold_resp.candidates.len(), 2);

    pipeline.close();
}

#[test]
fn smoke_sqlite_wal_pipeline_bfs_snapshot_export_keeps_shallow_directories() {
    let tmp = TempDir::new().expect("tempdir");
    let db_utf8 = tmp.path().join("index.db").to_string_lossy().into_owned();

    let vol_key = VolumeKey::new(
        [
            0x31, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE,
            0xFF, 0x03,
        ],
        0x3344_5566,
    );

    let pipeline = IndexPipeline::new();
    let mut integrity_failed = false;
    assert!(pipeline.open(&db_utf8, Some(&mut integrity_failed)));
    assert!(!integrity_failed);

    let vol_id = pipeline.resolve_volume(&vol_key);
    assert_ne!(vol_id.0, 0);

    // Deep lexicographically earlier chain C:\A\b\c\d\e\f alongside shallow top-level dirs.
    assert!(pipeline.apply_mft_batch_v2(
        vol_id,
        &[
            make_mft_v2(5, 5, "C:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(10, 5, "A", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(11, 10, "b", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(12, 11, "c", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(13, 12, "d", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(14, 13, "e", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(15, 14, "f", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(16, 10, "a1", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(17, 16, "a2", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(20, 5, "Users", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(21, 5, "Windows", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
        ],
    ));
    assert!(pipeline.mark_scan_complete(vol_id));

    let verify_shallow_cap4 = |snap: &BTreeMap<Vec<u16>, PooledSnapshotDirectory>| {
        assert_eq!(snap.len(), 4);
        assert!(snap.contains_key(&to_u16("C:")));
        assert!(snap.contains_key(&to_u16(r"C:\A")));
        assert!(snap.contains_key(&to_u16(r"C:\Users")));
        assert!(snap.contains_key(&to_u16(r"C:\Windows")));
        assert!(!snap.contains_key(&to_u16(r"C:\A\b")));
        assert!(!snap.contains_key(&to_u16(r"C:\A\b\c\d\e\f")));
        assert!(!snap.contains_key(&to_u16(r"C:\A\a1")));
    };

    // Hot projection BFS export.
    let hot_export = pipeline.export_directory_snapshot_bounded_pooled(vol_id, &to_u16("C:"), 4);
    verify_shallow_cap4(&hot_export);

    // Cold WAL BFS frontier export (force volume to stay evicted during export).
    pipeline.set_projection_memory_budget(128);
    pipeline.unload_volume_from_projection(vol_id);
    assert!(pipeline.is_volume_evicted(vol_id));
    let cold_export = pipeline.export_directory_snapshot_bounded_pooled(vol_id, &to_u16("C:"), 4);
    verify_shallow_cap4(&cold_export);

    pipeline.close();
}

/// Loading a volume blocks every other index user, so a small export must not trigger it.
#[test]
fn small_snapshot_export_does_not_load_a_large_volume() {
    let tmp = TempDir::new().expect("tempdir");
    let db_utf8 = tmp.path().join("index.db").to_string_lossy().into_owned();
    let pipeline = IndexPipeline::new();
    assert!(pipeline.open(&db_utf8, None));
    let vol_id = pipeline.resolve_volume(&VolumeKey::new([0x32; 16], 0x3344_5577));
    let mut records = vec![
        make_mft_v2(5, 5, "C:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
        make_mft_v2(6, 5, "Users", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
    ];
    for id in 100..1100u64 {
        records.push(make_mft_v2(id, 6, &format!("f{id}.txt"), 1, 1, 0));
    }
    assert!(pipeline.apply_mft_batch_v2(vol_id, &records));
    assert!(pipeline.mark_scan_complete(vol_id));
    pipeline.unload_volume_from_projection(vol_id);

    let root = pipeline.export_directory_snapshot_bounded_pooled(vol_id, &to_u16("C:"), 1);
    assert_eq!(root.len(), 1);
    assert!(root.contains_key(&to_u16("C:")));
    assert!(pipeline.is_volume_evicted(vol_id));

    // An export of comparable size still keeps the volume in memory for the next one.
    let all = pipeline.export_directory_snapshot_bounded_pooled(vol_id, &to_u16("C:"), 64);
    assert_eq!(all.len(), 2);
    assert!(!pipeline.is_volume_evicted(vol_id));

    pipeline.close();
}

#[test]
fn smoke_sqlite_wal_pipeline_subtree_scoped_search_matches_exact_folder_and_respects_exclusions() {
    let tmp = TempDir::new().expect("tempdir");
    let db_utf8 = tmp.path().join("index.db").to_string_lossy().into_owned();

    let vol_key = VolumeKey::new(
        [
            0x51, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE,
            0xFF, 0x05,
        ],
        0x5566_7788,
    );

    let pipeline = IndexPipeline::new();
    let mut integrity_failed = false;
    assert!(pipeline.open(&db_utf8, Some(&mut integrity_failed)));
    assert!(!integrity_failed);

    let vol_id = pipeline.resolve_volume(&vol_key);
    assert_ne!(vol_id.0, 0);

    let mut setting = VolumeSetting {
        key: r"Z:\".to_owned(),
        enabled: true,
        rules: Vec::new(),
    };
    pipeline.set_volume_rules(vol_id, setting.clone());

    // Ingest a hierarchy containing direct children, nested/deep subfolders,
    // an excluded subtree, and component-boundary sibling folders.
    assert!(pipeline.apply_mft_batch_v2(
        vol_id,
        &[
            make_mft_v2(5, 5, "Z:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(10, 5, "Work", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(
                11,
                10,
                "DirectMatch.txt",
                1024,
                4096,
                K_FILE_ATTRIBUTE_ARCHIVE,
            ),
            make_mft_v2(12, 10, "OtherFile.log", 256, 4096, K_FILE_ATTRIBUTE_ARCHIVE,),
            make_mft_v2(20, 10, "Sub", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(
                21,
                20,
                "NestedMatch.txt",
                2048,
                4096,
                K_FILE_ATTRIBUTE_ARCHIVE,
            ),
            make_mft_v2(22, 20, "Deep", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(
                23,
                22,
                "DeepMatch.txt",
                4096,
                4096,
                K_FILE_ATTRIBUTE_ARCHIVE,
            ),
            make_mft_v2(30, 10, "Excluded", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(
                31,
                30,
                "ExcludedMatch.txt",
                512,
                4096,
                K_FILE_ATTRIBUTE_ARCHIVE,
            ),
            make_mft_v2(40, 5, "WorkSibling", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(
                41,
                40,
                "SiblingMatch.txt",
                768,
                4096,
                K_FILE_ATTRIBUTE_ARCHIVE,
            ),
            make_mft_v2(50, 5, "OtherRoot", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(
                51,
                50,
                "OtherRootMatch.txt",
                900,
                4096,
                K_FILE_ATTRIBUTE_ARCHIVE,
            ),
        ],
    ));
    assert!(pipeline.mark_scan_complete(vol_id));

    // Apply exclusion rule after ingestion so ExcludedMatch.txt remains resident
    // in Projection and must be filtered by the O(subtree) search rule check.
    setting.rules = vec![DirectoryRule {
        path: r"Z:\Work\Excluded".to_owned(),
        include: false,
    }];
    pipeline.set_volume_rules(vol_id, setting);

    // 1) CurrentFolder (scope=0) on Z:\Work -> only DirectMatch.txt, examining only direct children.
    {
        let req = IndexedSearchRequest {
            request_id: 1,
            scope: 0, // CurrentFolder
            sort_field: 0,
            descending: false,
            max_results: 50,
            query: to_u16("Match"),
            scope_path: to_u16(r"Z:\Work"),
        };
        let mut timings = SearchTimings::default();
        let resp = pipeline.search_indexed(&req, Some(&mut timings), None);
        assert_eq!(resp.status, IndexedSearchStatus::Completed);
        assert_eq!(resp.candidates.len(), 1);
        assert_eq!(resp.candidates[0].name, to_u16("DirectMatch.txt"));
        assert_eq!(resp.candidates[0].folder, to_u16(r"Z:\Work"));
        assert_eq!(timings.projection_rows_examined, 4);
    }

    // 2) CurrentFolderAndSubfolders (scope=1) on Z:\Work -> exact 3 non-excluded descendants;
    //    excludes Z:\Work\Excluded, Z:\WorkSibling, and Z:\OtherRoot without scanning siblings.
    {
        let req = IndexedSearchRequest {
            request_id: 2,
            scope: 1, // CurrentFolderAndSubfolders
            sort_field: 0,
            descending: false,
            max_results: 50,
            query: to_u16("Match"),
            scope_path: to_u16(r"Z:\Work"),
        };
        let mut timings = SearchTimings::default();
        let resp = pipeline.search_indexed(&req, Some(&mut timings), None);
        assert_eq!(resp.status, IndexedSearchStatus::Completed);
        assert_eq!(resp.candidates.len(), 3);
        assert_eq!(timings.projection_rows_examined, 8);

        let mut found = HashMap::new();
        for c in &resp.candidates {
            found.insert(
                String::from_utf16_lossy(&c.name),
                String::from_utf16_lossy(&c.folder),
            );
        }
        assert_eq!(
            found.get("DirectMatch.txt").map(String::as_str),
            Some(r"Z:\Work")
        );
        assert_eq!(
            found.get("NestedMatch.txt").map(String::as_str),
            Some(r"Z:\Work\Sub")
        );
        assert_eq!(
            found.get("DeepMatch.txt").map(String::as_str),
            Some(r"Z:\Work\Sub\Deep")
        );
        assert!(!found.contains_key("ExcludedMatch.txt"));
        assert!(!found.contains_key("SiblingMatch.txt"));
        assert!(!found.contains_key("OtherRootMatch.txt"));
    }

    // 3) CurrentFolderAndSubfolders on deeper subfolder Z:\Work\Sub -> exact 2 matches, 3 rows examined.
    {
        let req = IndexedSearchRequest {
            request_id: 3,
            scope: 1,
            sort_field: 0,
            descending: false,
            max_results: 50,
            query: to_u16("Match"),
            scope_path: to_u16(r"Z:\Work\Sub"),
        };
        let mut timings = SearchTimings::default();
        let resp = pipeline.search_indexed(&req, Some(&mut timings), None);
        assert_eq!(resp.status, IndexedSearchStatus::Completed);
        assert_eq!(resp.candidates.len(), 2);
        assert_eq!(timings.projection_rows_examined, 3);
    }

    pipeline.close();
}

#[test]
fn smoke_sqlite_wal_pipeline_concurrent_searches_during_usn_mutations_and_eviction() {
    let tmp = TempDir::new().expect("tempdir");
    let db_utf8 = tmp.path().join("index.db").to_string_lossy().into_owned();

    let pipeline = Arc::new(IndexPipeline::new());
    assert!(pipeline.open(&db_utf8, None));

    let vol_key = VolumeKey::new([0x77; 16], 0xAABB_CCDD);
    let vol_id = pipeline.resolve_volume(&vol_key);
    assert_ne!(vol_id.0, 0);
    pipeline.set_volume_rules(
        vol_id,
        VolumeSetting {
            key: r"Z:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );

    let mut initial = vec![
        make_mft_v2(5, 5, "Z:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
        make_mft_v2(10, 5, "Shared", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
    ];
    for i in 0..200u64 {
        initial.push(make_mft_v2(
            100 + i,
            10,
            &format!("concurrent_item_{i:03}.txt"),
            1024 + i,
            4096,
            K_FILE_ATTRIBUTE_ARCHIVE,
        ));
    }
    assert!(pipeline.apply_mft_batch_v2(vol_id, &initial));
    assert!(pipeline.mark_scan_complete(vol_id));

    let stop = Arc::new(AtomicBool::new(false));
    let completed_reads = Arc::new(AtomicUsize::new(0));
    let start_barrier = Arc::new(Barrier::new(5));

    let mut readers = Vec::new();
    for tid in 0..4u64 {
        let p = Arc::clone(&pipeline);
        let stop_flag = Arc::clone(&stop);
        let count = Arc::clone(&completed_reads);
        let barrier = Arc::clone(&start_barrier);
        readers.push(thread::spawn(move || {
            barrier.wait();
            let mut seq = 1u64;
            while !stop_flag.load(Ordering::Acquire) {
                let req = IndexedSearchRequest {
                    request_id: (tid + 1) * 100_000 + seq,
                    scope: 3,
                    sort_field: 0,
                    descending: false,
                    max_results: 64,
                    query: to_u16("concurrent_item_"),
                    scope_path: Vec::new(),
                };
                let resp = p.search_indexed(&req, None, None);
                assert_eq!(
                    resp.status,
                    IndexedSearchStatus::Completed,
                    "concurrent search should never fail with Unavailable"
                );
                assert!(!resp.candidates.is_empty());
                let agg = p
                    .get_folder_aggregate(vol_id, FileId::from_ntfs(10))
                    .expect("aggregate available under concurrent load");
                assert!(agg.item_count >= 200);
                count.fetch_add(1, Ordering::Relaxed);
                seq += 1;
            }
        }));
    }

    start_barrier.wait();
    for step in 0..20u64 {
        let delta_name = to_u16(&format!("concurrent_item_extra_{step:02}.txt"));
        let usn = UsnDeltaV2 {
            fixed: UsnDeltaFixedV2 {
                usn: 1000 + step,
                file_reference_number: 5000 + step,
                parent_file_reference_number: 10,
                reason: 0x0000_0100, // FILE_CREATE
                timestamp: 500 + step,
                creation_time: 500,
                last_modified_time: 500 + step,
                last_access_time: 500,
                size_bytes: 2048,
                file_attributes: K_FILE_ATTRIBUTE_ARCHIVE,
                field_mask: K_USN_FIELD_MASK_V2 & !K_USN_FIELD_ALLOCATED_SIZE_BYTES,
                file_name_length_chars: delta_name.len() as u16,
            },
            file_name: delta_name,
        };
        assert!(pipeline.apply_usn_batch_v2(vol_id, &[usn]));
        if step == 8 {
            pipeline.unload_volume_from_projection(vol_id);
        } else if step == 14 {
            pipeline.rebuild_all(|_| {});
        }
        thread::sleep(Duration::from_millis(5));
    }

    stop.store(true, Ordering::Release);
    for h in readers {
        h.join().expect("reader thread joined");
    }
    assert!(completed_reads.load(Ordering::Relaxed) >= 4);

    let final_agg = pipeline
        .get_folder_aggregate(vol_id, FileId::from_ntfs(10))
        .expect("final aggregate");
    assert_eq!(final_agg.item_count, 220);

    pipeline.close();
}

// ---------------------------------------------------------------------------
// Suite 2: Real Win32 Named-Pipe IPC framing, handshake/heartbeat/scan frames,
//          bounds rejection, squat rejection, and clean shutdown
// ---------------------------------------------------------------------------

#[test]
fn smoke_ipc_named_pipe_overlapped_round_trip_bounds_rejection_and_squat_guard() {
    let pipe_name = format!(r"\\.\pipe\FastFiles.Smoke.{}", unique_token("ipc"));
    let sd = build_current_user_pipe_security_descriptor().expect("pipe SD");
    let sa = sd.as_security_attributes();

    let valid_frames_received = Arc::new(AtomicUsize::new(0));
    let invalid_frames_rejected = Arc::new(AtomicUsize::new(0));
    let scan_records_received = Arc::new(AtomicUsize::new(0));

    let listener = PipeListener::new();
    {
        let valid_cnt = Arc::clone(&valid_frames_received);
        let invalid_cnt = Arc::clone(&invalid_frames_rejected);
        let scan_cnt = Arc::clone(&scan_records_received);

        listener
            .start_with_shutdown(&pipe_name, Some(&sa), 8, move |server_pipe, shutdown| {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    let (status, maybe_frame) =
                        PipeFraming::read_frame_overlapped_detailed_with_validator(
                            &server_pipe,
                            Some(shutdown.as_ref()),
                            Some(deadline),
                            validate_frame,
                        );
                    match status {
                        FrameReadStatus::Ok => {
                            let frame = maybe_frame.expect("frame present");
                            valid_cnt.fetch_add(1, Ordering::Relaxed);
                            match MessageType::from_u16(frame.header.message_type) {
                                Some(MessageType::Handshake) => {
                                    let req = HandshakeRequest::decode(&frame.payload)
                                        .expect("valid handshake payload");
                                    assert_eq!(req.client_version, K_CURRENT_PROTOCOL_VERSION);
                                    let ack = HandshakeAckPayload {
                                        negotiated_version: K_CURRENT_PROTOCOL_VERSION,
                                    };
                                    assert!(PipeFraming::write_frame_overlapped(
                                        &server_pipe,
                                        MessageType::HandshakeAck.to_u16(),
                                        &ack.to_le_bytes(),
                                        Some(shutdown.as_ref()),
                                        Some(deadline),
                                    ));
                                }
                                Some(MessageType::Heartbeat) => {
                                    assert!(PipeFraming::write_frame_overlapped(
                                        &server_pipe,
                                        MessageType::HeartbeatAck.to_u16(),
                                        &frame.payload,
                                        Some(shutdown.as_ref()),
                                        Some(deadline),
                                    ));
                                }
                                Some(MessageType::ScanRecordBatchV2) => {
                                    let hdr = ScanRecordBatchV2Header::decode(
                                        &frame.payload[..ScanRecordBatchV2Header::WIRE_SIZE],
                                    )
                                    .expect("scan batch header");
                                    let cursor_end = ScanRecordBatchV2Header::WIRE_SIZE
                                        + hdr.resume_cursor_len as usize;
                                    let records = parse_mft_batch_v2(
                                        &frame.payload[cursor_end..],
                                        hdr.record_count,
                                    )
                                    .expect("valid MftRecordV2 batch");
                                    scan_cnt.fetch_add(records.len(), Ordering::Relaxed);

                                    let complete = ScanCompletePayload {
                                        volume_id: hdr.volume_id,
                                    };
                                    assert!(PipeFraming::write_frame_overlapped(
                                        &server_pipe,
                                        MessageType::ScanComplete.to_u16(),
                                        &complete.to_le_bytes(),
                                        Some(shutdown.as_ref()),
                                        Some(deadline),
                                    ));
                                }
                                _ => {}
                            }
                        }
                        FrameReadStatus::InvalidFrame(FrameValidation::RejectedOversizedFrame) => {
                            invalid_cnt.fetch_add(1, Ordering::Relaxed);
                            break;
                        }
                        _ => break,
                    }
                }
                // SAFETY: `server_pipe` is an open server named-pipe handle owned by this worker.
                unsafe {
                    let _ = FlushFileBuffers(server_pipe.as_raw());
                    let _ = DisconnectNamedPipe(server_pipe.as_raw());
                }
            })
            .expect("PipeListener::start_with_shutdown");
    }

    // Pipe-name squatting MUST fail loudly via FILE_FLAG_FIRST_PIPE_INSTANCE.
    let squatter = PipeListener::new();
    assert!(
        squatter.start(&pipe_name, Some(&sa), |_| {}).is_err(),
        "squatter listener must fail"
    );

    // 1) Handshake + Heartbeat + ScanRecordBatchV2 round-trip over a single connection.
    {
        let client = connect_pipe_client(&pipe_name);
        let deadline = Instant::now() + Duration::from_secs(5);

        let hs_req = HandshakeRequest {
            client_version: K_CURRENT_PROTOCOL_VERSION,
        };
        assert!(PipeFraming::write_frame_overlapped(
            &client,
            MessageType::Handshake.to_u16(),
            &hs_req.to_le_bytes(),
            None,
            Some(deadline),
        ));
        let hs_reply = PipeFraming::read_frame_overlapped(&client, None, Some(deadline))
            .expect("HandshakeAck reply");
        assert_eq!(
            hs_reply.header.message_type,
            MessageType::HandshakeAck.to_u16()
        );
        let hs_ack = HandshakeAckPayload::decode(&hs_reply.payload).expect("decode HandshakeAck");
        assert_eq!(hs_ack.negotiated_version, K_CURRENT_PROTOCOL_VERSION);

        let hb_payload = [0x10u8, 0x20, 0x30, 0x40];
        assert!(PipeFraming::write_frame_overlapped(
            &client,
            MessageType::Heartbeat.to_u16(),
            &hb_payload,
            None,
            Some(deadline),
        ));
        let hb_reply = PipeFraming::read_frame_overlapped(&client, None, Some(deadline))
            .expect("HeartbeatAck reply");
        assert_eq!(
            hb_reply.header.message_type,
            MessageType::HeartbeatAck.to_u16()
        );
        assert_eq!(hb_reply.payload, hb_payload);

        let records = vec![
            make_mft_v2(5, 5, "Z:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(
                42,
                5,
                "pipe_scan_file.bin",
                1234,
                4096,
                K_FILE_ATTRIBUTE_ARCHIVE,
            ),
        ];
        let hdr = ScanRecordBatchV2Header {
            volume_id: VolumeId(7),
            record_count: records.len() as u32,
            resume_cursor_len: 0,
            record_format_version: 2,
        };
        let mut batch_payload = hdr.to_le_bytes().to_vec();
        batch_payload.extend_from_slice(&serialize_mft_batch_v2(&records));

        assert!(PipeFraming::write_frame_overlapped(
            &client,
            MessageType::ScanRecordBatchV2.to_u16(),
            &batch_payload,
            None,
            Some(deadline),
        ));
        let scan_reply = PipeFraming::read_frame_overlapped(&client, None, Some(deadline))
            .expect("ScanComplete reply");
        assert_eq!(
            scan_reply.header.message_type,
            MessageType::ScanComplete.to_u16()
        );
        let done = ScanCompletePayload::decode(&scan_reply.payload).expect("ScanComplete decode");
        assert_eq!(done.volume_id, VolumeId(7));
    }

    // 2) Oversized frame header (> K_MAX_FRAME_SIZE) rejected before payload allocation.
    {
        let client = connect_pipe_client(&pipe_name);
        let bad_header = FrameHeader::new(
            K_MAX_FRAME_SIZE + 1,
            K_CURRENT_STRUCT_VERSION,
            MessageType::Heartbeat.to_u16(),
        )
        .to_le_bytes();

        let ev = ff_ipc::handle::EventGuard::new_manual_reset(false).expect("event");
        // SAFETY: `OVERLAPPED` is a plain Win32 POD struct.
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = ev.as_raw();
        let mut written = 0u32;
        // SAFETY: `client` is an open overlapped pipe handle and `bad_header` outlives the I/O wait.
        let ok = unsafe {
            WriteFile(
                client.as_raw(),
                bad_header.as_ptr().cast(),
                FRAME_HEADER_SIZE as u32,
                &raw mut written,
                &raw mut ov,
            )
        };
        // SAFETY: `GetLastError` reads the calling thread's last-error slot from `WriteFile`.
        let last_err = unsafe { GetLastError() };
        if ok == 0 && last_err == ERROR_IO_PENDING {
            let _ = ev.wait(2000);
            // SAFETY: `ov` is complete or being queried after wait.
            unsafe {
                let _ = GetOverlappedResult(client.as_raw(), &raw mut ov, &raw mut written, 0);
            }
        }

        let deadline = Instant::now() + Duration::from_secs(5);
        let no_reply = PipeFraming::read_frame_overlapped(&client, None, Some(deadline));
        assert!(no_reply.is_none());
    }

    listener.stop();
    assert_eq!(valid_frames_received.load(Ordering::Relaxed), 3);
    assert_eq!(invalid_frames_rejected.load(Ordering::Relaxed), 1);
    assert_eq!(scan_records_received.load(Ordering::Relaxed), 2);
}

// ---------------------------------------------------------------------------
// Suite 3: Real SnapshotPublisher generation-named kernel file mapping,
//          non-zero generation sentinel check, and bounded retained cleanup
// ---------------------------------------------------------------------------

#[test]
fn smoke_snapshot_section_start_publishes_valid_generation_sentinel_and_bounded_cleanup() {
    let session_id = current_session_id();
    let prefix_override = format!(r"Local\FastFiles.SmokeSnap.{}", unique_token("snap"));

    let publisher = SnapshotPublisher::new();
    assert!(publisher.start(session_id, Some(&prefix_override)));
    assert_eq!(publisher.current_generation(), K_FIRST_GENERATION);

    let full_prefix = publisher.section_name();
    let gen1_name = publisher.current_section_name();
    assert_eq!(gen1_name, format!("{full_prefix}.{K_FIRST_GENERATION}"));

    // Generation 0 sentinel MUST NOT be accepted as a committed snapshot.
    assert!(read_mapped_snapshot_section(&gen1_name, 0).is_none());

    // First generation published by start() must be readable and parseable (empty snapshot).
    let gen1 = read_mapped_snapshot_section(&gen1_name, K_FIRST_GENERATION)
        .expect("initial generation 1 readable");
    assert!(gen1.is_empty());

    // Publish populated pooled snapshot -> monotonic generation increment and exact read-back.
    let mut builder = PooledSnapshotDirectoryBuilder::new();
    builder.set_status(DirectoryEnumerationStatus::Success);
    assert!(builder.add_entry(
        &to_u16("alpha.txt"),
        false,
        512,
        4096,
        true,
        K_FILE_ATTRIBUTE_ARCHIVE,
        1,
        2,
        0,
        0,
        0,
        0,
        0,
    ));
    let mut pooled = BTreeMap::new();
    let smoke_dir = to_u16(r"C:\SmokeDir");
    pooled.insert(smoke_dir.clone(), builder.build());

    let refs: Vec<(
        &[u16],
        &ff_protocol::snapshot_format::PooledSnapshotDirectory,
    )> = pooled.iter().map(|(k, v)| (k.as_slice(), v)).collect();
    let gen2_id = publisher.publish_pooled_slice(&refs, None);
    assert_eq!(gen2_id, K_FIRST_GENERATION + 1);

    let gen2_name = publisher.current_section_name();
    let gen2 = read_mapped_snapshot_section(&gen2_name, gen2_id).expect("gen2 readable");
    let dir = gen2.get(&smoke_dir).expect("SmokeDir present");
    assert_eq!(dir.entries.len(), 1);
    assert_eq!(dir.entries[0].name, to_u16("alpha.txt"));
    assert_eq!(dir.entries[0].size_bytes, 512);
    assert_eq!(dir.entries[0].allocated_size_bytes, 4096);

    // Publish additional generations beyond K_MAX_RETAINED_PREVIOUS_MAPPINGS (4)
    // and verify bounded cleanup unmaps/closes oldest mappings while retaining recent 4 + current.
    let mut latest_gen = gen2_id;
    for step in 0..5u64 {
        let mut step_builder = PooledSnapshotDirectoryBuilder::new();
        step_builder.set_status(DirectoryEnumerationStatus::Success);
        assert!(step_builder.add_entry(
            &to_u16(&format!("step_{step}.txt")),
            false,
            100 + step,
            4096,
            true,
            K_FILE_ATTRIBUTE_ARCHIVE,
            1,
            2,
            0,
            0,
            0,
            0,
            0,
        ));
        let mut step_map = BTreeMap::new();
        step_map.insert(smoke_dir.clone(), step_builder.build());
        let step_refs: Vec<(
            &[u16],
            &ff_protocol::snapshot_format::PooledSnapshotDirectory,
        )> = step_map.iter().map(|(k, v)| (k.as_slice(), v)).collect();
        latest_gen = publisher.publish_pooled_slice(&step_refs, None);
        assert_eq!(latest_gen, gen2_id + step + 1);
    }
    assert_eq!(latest_gen, 7);

    // With current = 7 and K_MAX_RETAINED_PREVIOUS_MAPPINGS = 4:
    // Generations 1 and 2 have been evicted; generations 3, 4, 5, 6, 7 remain alive.
    assert!(!mapped_section_exists(&format!("{full_prefix}.1")));
    assert!(!mapped_section_exists(&format!("{full_prefix}.2")));
    for retained in (latest_gen - K_MAX_RETAINED_PREVIOUS_MAPPINGS as u64)..=latest_gen {
        let sec = format!("{full_prefix}.{retained}");
        let parsed = read_mapped_snapshot_section(&sec, retained)
            .unwrap_or_else(|| panic!("retained generation {retained} must be readable"));
        assert!(parsed.contains_key(&smoke_dir));
    }

    publisher.stop();
    assert_eq!(publisher.current_generation(), 0);
    assert!(!mapped_section_exists(&format!(
        "{full_prefix}.{latest_gen}"
    )));
}

// ---------------------------------------------------------------------------
// Suite 4: End-to-end UiServer degraded browsing + watcher updates +
//          FolderAggregate + IndexedSearch/Cancel + ReleaseDirectoryWatches +
//          wire budget truncation + StorageSnapshot round-trip
// ---------------------------------------------------------------------------

#[test]
fn smoke_uiserver_degraded_e2e_subscribe_browse_watcher_aggregate_search_cancel_and_release() {
    let tmp = TempDir::new().expect("tempdir");
    let watched_dir = tmp.path().join("watched");
    let db_dir = tmp.path().join("db");
    fs::create_dir_all(&watched_dir).expect("create watched_dir");
    fs::create_dir_all(&db_dir).expect("create db_dir");

    let hello_path = watched_dir.join("hello.txt");
    fs::write(&hello_path, b"FastFiles smoke payload").expect("write hello.txt");
    fs::create_dir(watched_dir.join("SubDir")).expect("create SubDir");

    let target_dir_str = watched_dir.to_string_lossy().into_owned();
    let target_dir_u16 = to_u16(&target_dir_str);

    // Verify direct degraded enumeration first.
    let direct_enum = enumerate_directory_degraded_str(&target_dir_str);
    assert_eq!(direct_enum.status, EnumerationStatus::Success);
    assert_eq!(direct_enum.entries.len(), 2);

    // Populate a synthetic volume in IndexPipeline for FolderAggregate + Search + Cancel checks.
    let db_utf8 = db_dir.join("engine.db").to_string_lossy().into_owned();
    let pipeline = Arc::new(IndexPipeline::new());
    assert!(pipeline.open(&db_utf8, None));
    let vol_id = pipeline.resolve_volume(&VolumeKey::new([0x88; 16], 0x8899_AABB));
    assert_ne!(vol_id.0, 0);
    pipeline.set_volume_rules(
        vol_id,
        VolumeSetting {
            key: r"Z:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );
    assert!(pipeline.apply_mft_batch_v2(
        vol_id,
        &[
            make_mft_v2(5, 5, "Z:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(10, 5, "IndexedDir", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(
                11,
                10,
                "ui_e2e_indexed_report.pdf",
                4096,
                8192,
                K_FILE_ATTRIBUTE_ARCHIVE,
            ),
            make_mft_v2(
                12,
                10,
                "ui_e2e_notes.txt",
                512,
                4096,
                K_FILE_ATTRIBUTE_ARCHIVE,
            ),
        ],
    ));
    assert!(pipeline.mark_scan_complete(vol_id));

    let harness = UiTestHarness::start("degraded", Arc::clone(&pipeline));
    let client = connect_pipe_client(&harness.pipe_name);
    let deadline = Instant::now() + Duration::from_secs(10);

    // 1) Subscribe -> SubscribeAck
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::Subscribe.to_u16(),
        &[],
        None,
        Some(deadline),
    ));
    let ack_frame = read_ui_frame_checked(&client, deadline);
    assert_eq!(
        ack_frame.header.message_type,
        UiMessageType::SubscribeAck.to_u16()
    );
    let ack = SubscribeAckPayload::decode(&ack_frame.payload).expect("SubscribeAck decode");
    assert_ne!(ack.generation_id, 0);
    // `SubscribeAckPayload::section_name` is the bare section prefix (`<prefix>.{guid}`)
    // without a trailing `.<gen>` suffix; clients map `{section_name}.{generation_id}`.
    let base_prefix = String::from_utf16_lossy(&ack.section_name);
    assert!(
        read_mapped_snapshot_section(
            &format!("{base_prefix}.{}", ack.generation_id),
            ack.generation_id,
        )
        .is_some(),
        "SubscribeAck prefix `{base_prefix}` must open generation {}",
        ack.generation_id
    );

    // 2) RequestDirectory -> NewGeneration -> parse mapped snapshot
    let req_dir = RequestDirectoryPayload {
        path: target_dir_u16.clone(),
    };
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::RequestDirectory.to_u16(),
        &req_dir.encode().expect("encode RequestDirectory"),
        None,
        Some(deadline),
    ));

    let wait_for_snapshot = |min_gen: u64,
                             pred: &dyn Fn(&SnapshotDirectory) -> bool|
     -> (u64, BTreeMap<Vec<u16>, SnapshotDirectory>) {
        let wait_deadline = Instant::now() + Duration::from_secs(6);
        let mut seen = Vec::new();
        while Instant::now() < wait_deadline {
            let (status, maybe_msg) = PipeFraming::read_frame_overlapped_detailed_with_validator(
                &client,
                None,
                Some(wait_deadline),
                validate_ui_frame,
            );
            if status != FrameReadStatus::Ok {
                seen.push(format!("status={status:?}"));
                break;
            }
            let msg = maybe_msg.expect("frame present on Ok");
            seen.push(format!("msg_type={}", msg.header.message_type));
            if msg.header.message_type == UiMessageType::NewGeneration.to_u16() {
                let gen_payload =
                    NewGenerationPayload::decode(&msg.payload).expect("NewGeneration decode");
                seen.push(format!("gen={}", gen_payload.generation_id));
                if gen_payload.generation_id > min_gen {
                    let sec_name = format!("{base_prefix}.{}", gen_payload.generation_id);
                    let snap_opt =
                        read_mapped_snapshot_section(&sec_name, gen_payload.generation_id);
                    seen.push(format!("mapped_ok={}", snap_opt.is_some()));
                    if let Some(snap) = snap_opt {
                        let matched_dir = snap
                            .iter()
                            .find(|(p, _)| windows_path_equal_u16(p, &target_dir_u16));
                        seen.push(format!(
                            "dir_found={} keys={:?}",
                            matched_dir.is_some(),
                            snap.keys()
                                .map(|k| String::from_utf16_lossy(k))
                                .collect::<Vec<_>>()
                        ));
                        if let Some((_, dir)) = matched_dir {
                            seen.push(format!(
                                "entries={:?}",
                                dir.entries
                                    .iter()
                                    .map(|e| (
                                        String::from_utf16_lossy(&e.name),
                                        e.is_directory,
                                        e.size_bytes
                                    ))
                                    .collect::<Vec<_>>()
                            ));
                            if pred(dir) {
                                return (gen_payload.generation_id, snap);
                            }
                        }
                    }
                }
            }
        }
        panic!("timed out waiting for NewGeneration matching predicate; seen: {seen:?}");
    };

    let (gen_initial, _) = wait_for_snapshot(ack.generation_id, &|dir| {
        dir.status == DirectoryEnumerationStatus::Success
            && dir.entries.len() == 2
            && dir
                .entries
                .iter()
                .any(|e| e.name == to_u16("hello.txt") && !e.is_directory && e.size_bytes == 23)
            && dir
                .entries
                .iter()
                .any(|e| e.name == to_u16("SubDir") && e.is_directory)
    });

    // 3) Create, modify, and delete files in watched directory -> automatic watcher NewGeneration
    let created_path = watched_dir.join("created_watch.txt");
    fs::write(&created_path, b"new").expect("create created_watch.txt");
    let (gen_created, _) = wait_for_snapshot(gen_initial, &|dir| {
        dir.entries.len() == 3
            && dir
                .entries
                .iter()
                .any(|e| e.name == to_u16("created_watch.txt") && e.size_bytes == 3)
    });

    fs::write(&hello_path, b"FastFiles smoke payload updated").expect("modify hello.txt");
    let (gen_modified, _) = wait_for_snapshot(gen_created, &|dir| {
        dir.entries
            .iter()
            .any(|e| e.name == to_u16("hello.txt") && e.size_bytes == 31)
    });

    fs::remove_file(&created_path).expect("delete created_watch.txt");
    let (_gen_deleted, _) = wait_for_snapshot(gen_modified, &|dir| {
        dir.entries.len() == 2
            && !dir
                .entries
                .iter()
                .any(|e| e.name == to_u16("created_watch.txt"))
    });

    // 4) RequestFolderAggregate -> FolderAggregateResultV2
    let agg_req = RequestFolderAggregatePayload {
        request_id: 201,
        volume_row_id: vol_id.0,
        parent_frn_low: 10,
        parent_frn_high: 0,
    };
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::RequestFolderAggregate.to_u16(),
        &agg_req.to_le_bytes(),
        None,
        Some(deadline),
    ));
    let mut agg_result: Option<FolderAggregateResultV2Payload> = None;
    for _ in 0..16 {
        let msg = read_ui_frame_checked(&client, deadline);
        if msg.header.message_type == UiMessageType::FolderAggregateResultV2.to_u16() {
            agg_result = FolderAggregateResultV2Payload::decode(&msg.payload);
            break;
        }
    }
    let agg_result = agg_result.expect("FolderAggregateResultV2 received");
    assert_eq!(agg_result.request_id, 201);
    assert_eq!(agg_result.status, FolderAggregateStatus::Resolved);
    assert_eq!(agg_result.item_count, 2);
    assert_eq!(agg_result.total_size_bytes, 4608);
    assert_eq!(agg_result.total_allocated_size_bytes, 12288);

    // 5) RequestIndexedSearch -> IndexedSearchResultV2
    let search_req = IndexedSearchRequest {
        request_id: 301,
        scope: 3,
        sort_field: 0,
        descending: false,
        max_results: 32,
        query: to_u16("ui_e2e_indexed_report"),
        scope_path: Vec::new(),
    };
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::RequestIndexedSearch.to_u16(),
        &serialize_indexed_search_request(&search_req).expect("serialize search"),
        None,
        Some(deadline),
    ));
    let mut search_resp: Option<IndexedSearchResponse> = None;
    for _ in 0..16 {
        let msg = read_ui_frame_checked(&client, deadline);
        if msg.header.message_type == UiMessageType::IndexedSearchResultV2.to_u16() {
            search_resp = parse_indexed_search_response_v2(&msg.payload);
            break;
        }
    }
    let search_resp = search_resp.expect("IndexedSearchResultV2 received");
    assert_eq!(search_resp.request_id, 301);
    assert_eq!(search_resp.status, IndexedSearchStatus::Completed);
    assert_eq!(search_resp.candidates.len(), 1);
    assert_eq!(
        search_resp.candidates[0].name,
        to_u16("ui_e2e_indexed_report.pdf")
    );

    // 6) CancelIndexedSearch: stall in-flight search at WorkStarted, cancel it, then run follow-up search.
    let work_entered = Arc::new(AtomicBool::new(false));
    let release_hook = Arc::new(AtomicBool::new(false));
    {
        let entered = Arc::clone(&work_entered);
        let release = Arc::clone(&release_hook);
        pipeline.set_search_test_hooks(SearchTestHooks {
            on_phase: Some(Arc::new(move |phase| {
                if phase == SearchPhase::WorkStarted {
                    entered.store(true, Ordering::Release);
                    let wait_until = Instant::now() + Duration::from_secs(3);
                    while !release.load(Ordering::Acquire) && Instant::now() < wait_until {
                        thread::sleep(Duration::from_millis(5));
                    }
                }
            })),
            ..Default::default()
        });
    }

    let cancelled_req = IndexedSearchRequest {
        request_id: 302,
        query: to_u16("ui_e2e_notes"),
        ..search_req.clone()
    };
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::RequestIndexedSearch.to_u16(),
        &serialize_indexed_search_request(&cancelled_req).expect("serialize cancelled search"),
        None,
        Some(deadline),
    ));
    let hook_deadline = Instant::now() + Duration::from_secs(3);
    while !work_entered.load(Ordering::Acquire) && Instant::now() < hook_deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        work_entered.load(Ordering::Acquire),
        "search entered WorkStarted"
    );

    let cancel_payload = CancelIndexedSearchPayload { request_id: 302 };
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::CancelIndexedSearch.to_u16(),
        &cancel_payload.to_le_bytes(),
        None,
        Some(deadline),
    ));
    // Give server reader loop a moment to process CancelIndexedSearch before releasing worker.
    thread::sleep(Duration::from_millis(30));
    pipeline.set_search_test_hooks(SearchTestHooks::default());
    release_hook.store(true, Ordering::Release);

    let followup_req = IndexedSearchRequest {
        request_id: 303,
        query: to_u16("ui_e2e_notes"),
        ..search_req
    };
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::RequestIndexedSearch.to_u16(),
        &serialize_indexed_search_request(&followup_req).expect("serialize followup search"),
        None,
        Some(deadline),
    ));
    let mut followup_resp: Option<IndexedSearchResponse> = None;
    for _ in 0..16 {
        let msg = read_ui_frame_checked(&client, deadline);
        if msg.header.message_type == UiMessageType::IndexedSearchResultV2.to_u16() {
            let parsed = parse_indexed_search_response_v2(&msg.payload).expect("decode search v2");
            assert_ne!(parsed.request_id, 302, "cancelled search must not reply");
            if parsed.request_id == 303 {
                followup_resp = Some(parsed);
                break;
            }
        }
    }
    let followup_resp = followup_resp.expect("follow-up search response received");
    assert_eq!(followup_resp.status, IndexedSearchStatus::Completed);
    assert_eq!(followup_resp.candidates.len(), 1);
    assert_eq!(followup_resp.candidates[0].name, to_u16("ui_e2e_notes.txt"));

    // 7) ReleaseDirectoryWatches -> ReleaseDirectoryWatchesAck, verify watcher stops firing
    let release_req = serialize_release_directory_watches_request(401, &[target_dir_u16])
        .expect("serialize ReleaseDirectoryWatches");
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::ReleaseDirectoryWatches.to_u16(),
        &release_req,
        None,
        Some(deadline),
    ));
    let mut release_ack: Option<ReleaseDirectoryWatchesAckPayload> = None;
    for _ in 0..16 {
        let msg = read_ui_frame_checked(&client, deadline);
        if msg.header.message_type == UiMessageType::ReleaseDirectoryWatchesAck.to_u16() {
            release_ack = ReleaseDirectoryWatchesAckPayload::decode(&msg.payload);
            break;
        }
    }
    let release_ack = release_ack.expect("ReleaseDirectoryWatchesAck received");
    assert_eq!(release_ack.request_id, 401);
    assert!(release_ack.released_count >= 1);

    fs::write(watched_dir.join("after_release.txt"), b"unwatched").expect("write after release");
    let (_, post_release_frame) = PipeFraming::read_frame_overlapped_detailed_with_validator(
        &client,
        None,
        Some(Instant::now() + Duration::from_millis(200)),
        validate_ui_frame,
    );
    if let Some(frame) = post_release_frame {
        assert_ne!(
            frame.header.message_type,
            UiMessageType::NewGeneration.to_u16(),
            "no watcher NewGeneration expected after ReleaseDirectoryWatches"
        );
    }

    drop(client);
    harness.shutdown();
}

#[test]
fn smoke_uiserver_degraded_e2e_broad_indexed_search_truncates_cleanly_within_wire_budget() {
    let tmp = TempDir::new().expect("tempdir");
    let db_utf8 = tmp.path().join("index.db").to_string_lossy().into_owned();

    let vol_key = VolumeKey::new(
        [
            0x41, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE,
            0xFF, 0x04,
        ],
        0x4455_6677,
    );

    let pipeline = Arc::new(IndexPipeline::new());
    let mut integrity_failed = false;
    assert!(pipeline.open(&db_utf8, Some(&mut integrity_failed)));
    assert!(!integrity_failed);

    let vol_id = pipeline.resolve_volume(&vol_key);
    assert_ne!(vol_id.0, 0);
    pipeline.set_volume_rules(
        vol_id,
        VolumeSetting {
            key: r"Z:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );

    let mut batch = Vec::with_capacity(4206);
    batch.push(make_mft_v2(5, 5, "Z:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY));
    batch.push(make_mft_v2(
        10,
        5,
        "Workspace",
        0,
        0,
        K_FILE_ATTRIBUTE_DIRECTORY,
    ));
    batch.push(make_mft_v2(
        11,
        10,
        "FastFilesRegression",
        0,
        0,
        K_FILE_ATTRIBUTE_DIRECTORY,
    ));
    batch.push(make_mft_v2(
        12,
        11,
        "WireFrameBudgetDirectory",
        0,
        0,
        K_FILE_ATTRIBUTE_DIRECTORY,
    ));
    batch.push(make_mft_v2(
        13,
        12,
        "NestedLevelOne",
        0,
        0,
        K_FILE_ATTRIBUTE_DIRECTORY,
    ));
    batch.push(make_mft_v2(
        14,
        13,
        "NestedLevelTwo",
        0,
        0,
        K_FILE_ATTRIBUTE_DIRECTORY,
    ));

    for i in 0..4200u64 {
        batch.push(make_mft_v2(
            1000 + i,
            14,
            &format!("alpha_wire_budget_candidate_entry_{i:04}.dat"),
            4096 + i,
            8192,
            K_FILE_ATTRIBUTE_ARCHIVE,
        ));
    }
    assert!(pipeline.apply_mft_batch_v2(vol_id, &batch));
    assert!(pipeline.mark_scan_complete(vol_id));

    let harness = UiTestHarness::start("budget", Arc::clone(&pipeline));
    let client = connect_pipe_client(&harness.pipe_name);
    let deadline = Instant::now() + Duration::from_secs(10);

    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::Subscribe.to_u16(),
        &[],
        None,
        Some(deadline),
    ));
    let ack = read_ui_frame_checked(&client, deadline);
    assert_eq!(
        ack.header.message_type,
        UiMessageType::SubscribeAck.to_u16()
    );

    let search_req = IndexedSearchRequest {
        request_id: 42,
        scope: 3,      // AllIndexedLocations
        sort_field: 0, // Relevance
        descending: false,
        max_results: K_MAX_INDEXED_SEARCH_RESULT_COUNT,
        query: to_u16("a"),
        scope_path: Vec::new(),
    };
    let req_payload = serialize_indexed_search_request(&search_req).expect("serialize search");
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::RequestIndexedSearch.to_u16(),
        &req_payload,
        None,
        Some(deadline),
    ));

    let mut result_frame: Option<ReceivedFrame> = None;
    for _ in 0..16 {
        let msg = read_ui_frame_checked(&client, deadline);
        if msg.header.message_type == UiMessageType::IndexedSearchResultV2.to_u16() {
            result_frame = Some(msg);
            break;
        }
    }
    let result_frame = result_frame.expect("IndexedSearchResultV2 received");
    assert!(result_frame.payload.len() + FRAME_HEADER_SIZE <= K_MAX_FRAME_SIZE as usize);

    let parsed =
        parse_indexed_search_response_v2(&result_frame.payload).expect("parse search response v2");
    assert_eq!(parsed.request_id, 42);
    assert_eq!(parsed.status, IndexedSearchStatus::Completed);
    assert!(parsed.truncated);
    assert!(!parsed.candidates.is_empty());
    assert!(parsed.candidates.len() < K_MAX_INDEXED_SEARCH_RESULT_COUNT as usize);

    drop(client);
    harness.shutdown();
}

#[test]
fn smoke_uiserver_degraded_e2e_storage_snapshot_export_and_bounded_cleanup() {
    let tmp = TempDir::new().expect("tempdir");
    let db_utf8 = tmp.path().join("index.db").to_string_lossy().into_owned();

    let vol_key = VolumeKey::new(
        [
            0x61, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE,
            0xFF, 0x06,
        ],
        0x6677_8899,
    );

    let pipeline = Arc::new(IndexPipeline::new());
    let mut integrity_failed = false;
    assert!(pipeline.open(&db_utf8, Some(&mut integrity_failed)));
    assert!(!integrity_failed);

    let vol_id = pipeline.resolve_volume(&vol_key);
    assert_ne!(vol_id.0, 0);

    let mut setting = VolumeSetting {
        key: r"Z:\".to_owned(),
        enabled: true,
        rules: Vec::new(),
    };
    pipeline.set_volume_rules(vol_id, setting.clone());

    assert!(pipeline.apply_mft_batch_v2(
        vol_id,
        &[
            make_mft_v2(5, 5, "Z:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(10, 5, "Docs", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(11, 10, "report.pdf", 12345, 16384, K_FILE_ATTRIBUTE_ARCHIVE,),
            make_mft_v2(
                12,
                10,
                "cloud.bin",
                50000,
                0,
                K_FILE_ATTRIBUTE_ARCHIVE | K_ATTR_RECALL_ON_DATA_ACCESS,
            ),
            make_mft_v2(13, 10, "Nested", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(
                14,
                13,
                "archive.zip",
                8192,
                4096,
                K_FILE_ATTRIBUTE_ARCHIVE | K_ATTR_COMPRESSED,
            ),
            make_mft_v2(20, 5, "Ignored", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(21, 20, "secret.dat", 999, 4096, K_FILE_ATTRIBUTE_ARCHIVE,),
        ],
    ));
    assert!(pipeline.mark_scan_complete(vol_id));

    // Add exclusion rule after ingest to verify export_storage_snapshot honors volume rules too.
    setting.rules = vec![DirectoryRule {
        path: r"Z:\Ignored".to_owned(),
        include: false,
    }];
    pipeline.set_volume_rules(vol_id, setting);

    let harness = UiTestHarness::start("storsnap", Arc::clone(&pipeline));
    let client = connect_pipe_client(&harness.pipe_name);
    let deadline = Instant::now() + Duration::from_secs(10);

    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::Subscribe.to_u16(),
        &[],
        None,
        Some(deadline),
    ));
    let ack = read_ui_frame_checked(&client, deadline);
    assert_eq!(
        ack.header.message_type,
        UiMessageType::SubscribeAck.to_u16()
    );

    let send_and_read_storage_ready = |request_id: u64, scope_path: &str| -> StorageSnapshotReady {
        let req_payload = serialize_request_storage_snapshot(&RequestStorageSnapshot {
            request_id,
            scope_path: to_u16(scope_path),
        })
        .expect("serialize RequestStorageSnapshot");
        assert!(PipeFraming::write_frame_overlapped(
            &client,
            UiMessageType::RequestStorageSnapshot.to_u16(),
            &req_payload,
            None,
            Some(deadline),
        ));
        for _ in 0..16 {
            let msg = read_ui_frame_checked(&client, deadline);
            if msg.header.message_type == UiMessageType::StorageSnapshotReady.to_u16() {
                return parse_storage_snapshot_ready(&msg.payload)
                    .expect("parse StorageSnapshotReady");
            }
        }
        panic!("timed out waiting for StorageSnapshotReady");
    };

    // 1) Subfolder export: Z:\Docs -> Ready + OpenFileMappingW(FILE_MAP_READ) -> parse_storage_snapshot.
    let section_101 = {
        let ready = send_and_read_storage_ready(101, r"Z:\Docs");
        assert_eq!(ready.request_id, 101);
        assert_eq!(ready.status, StorageSnapshotStatus::Ready);
        assert!(ready.payload_bytes > 0);
        assert!(!ready.section_name.is_empty());

        let sec_name = String::from_utf16_lossy(&ready.section_name);
        let snap = read_mapped_storage_snapshot_section(&sec_name, ready.payload_bytes)
            .expect("mapped storage snapshot readable");
        assert_eq!(snap.root_path, to_u16(r"Z:\Docs"));
        assert!(!snap.is_partial);
        assert_eq!(snap.nodes.len(), 5);

        let mut idx_by_name = HashMap::new();
        for (i, n) in snap.nodes.iter().enumerate() {
            let start = n.name_offset as usize;
            let end = start + n.name_len as usize;
            let name = String::from_utf16_lossy(&snap.name_pool[start..end]);
            idx_by_name.insert(name, i);
        }

        let docs_idx = *idx_by_name.get("Docs").expect("Docs node");
        assert_eq!(docs_idx, 0);
        let root_node = &snap.nodes[docs_idx];
        assert_eq!(root_node.parent_idx, u32::MAX);
        assert_ne!(root_node.flags & StorageSnapshotNodeFlags::DIR.bits(), 0);

        let report_node = &snap.nodes[*idx_by_name.get("report.pdf").expect("report.pdf")];
        assert_eq!(report_node.parent_idx, 0);
        assert_eq!(report_node.logical_bytes, 12345);
        assert_eq!(report_node.allocated_bytes, 16384);
        assert_ne!(
            report_node.flags & StorageSnapshotNodeFlags::ALLOCATED_KNOWN.bits(),
            0
        );

        let cloud_node = &snap.nodes[*idx_by_name.get("cloud.bin").expect("cloud.bin")];
        assert_eq!(cloud_node.parent_idx, 0);
        assert_eq!(cloud_node.logical_bytes, 50000);
        assert_ne!(
            cloud_node.flags & StorageSnapshotNodeFlags::CLOUD_PLACEHOLDER.bits(),
            0
        );

        let nested_idx = *idx_by_name.get("Nested").expect("Nested") as u32;
        let archive_node = &snap.nodes[*idx_by_name.get("archive.zip").expect("archive.zip")];
        assert_eq!(archive_node.parent_idx, nested_idx);
        assert_eq!(archive_node.logical_bytes, 8192);
        assert_eq!(archive_node.allocated_bytes, 4096);
        assert_ne!(
            archive_node.flags & StorageSnapshotNodeFlags::SPARSE_OR_COMPRESSED.bits(),
            0
        );

        sec_name
    };

    // 2) Volume root export: Z:\ excludes Z:\Ignored per VolumeSetting rules.
    {
        let ready = send_and_read_storage_ready(102, r"Z:\");
        assert_eq!(ready.request_id, 102);
        assert_eq!(ready.status, StorageSnapshotStatus::Ready);

        let sec_name = String::from_utf16_lossy(&ready.section_name);
        let snap = read_mapped_storage_snapshot_section(&sec_name, ready.payload_bytes)
            .expect("root storage snapshot readable");
        assert_eq!(snap.root_path, to_u16(r"Z:\"));
        assert_eq!(snap.nodes.len(), 6);
        for n in &snap.nodes {
            let start = n.name_offset as usize;
            let end = start + n.name_len as usize;
            let name = String::from_utf16_lossy(&snap.name_pool[start..end]);
            assert_ne!(name, "Ignored");
            assert_ne!(name, "secret.dat");
        }
    }

    // 3) Unindexed volume request returns NotIndexed with zero payload and empty section name.
    {
        let ready = send_and_read_storage_ready(103, r"Y:\Missing");
        assert_eq!(ready.request_id, 103);
        assert_eq!(ready.status, StorageSnapshotStatus::NotIndexed);
        assert_eq!(ready.payload_bytes, 0);
        assert!(ready.section_name.is_empty());
    }

    // 4) Publish additional storage snapshots to verify bounded 2-mapping retention
    //    evicts section_101 cleanly while latest remains mapped.
    let ready_104 = send_and_read_storage_ready(104, r"Z:\Docs");
    assert_eq!(ready_104.status, StorageSnapshotStatus::Ready);
    assert!(!mapped_section_exists(&section_101));
    assert!(mapped_section_exists(&String::from_utf16_lossy(
        &ready_104.section_name
    )));

    drop(client);
    harness.shutdown();
}

#[test]
fn b3_b4_large_unchanged_spilled_pass_and_paused_chunk_visibility() {
    use ff_engine::index_pipeline::ReconciliationPassOutcome;
    use ff_protocol::records::{K_USN_FIELD_MASK_ALL, UsnDeltaFixedV2, UsnDeltaV2};

    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("b3_b4_smoke.db");
    let cache_path = tmp.path().join("b3_b4_smoke.ffidx");
    let wal_path = std::path::PathBuf::from(format!("{}-wal", db_path.display()));
    let pipe = Arc::new(IndexPipeline::new());
    assert!(pipe.open(&db_path.to_string_lossy(), None));
    // Force multi-run spilling on a moderate volume (4 KiB = 256 resident IDs).
    pipe.set_reconciliation_seen_budget_bytes(4096);

    let key = VolumeKey::new([0xB3; 16], 0x4444_5555);
    let vol_id = pipe.resolve_volume(&key);
    assert!(pipe.set_volume_available(vol_id, true, 1));
    pipe.set_volume_rules(
        vol_id,
        VolumeSetting {
            key: r"C:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );

    let mut records = Vec::with_capacity(6_300);
    records.push(make_mft_v2(5, 5, "C:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY));
    records.push(make_mft_v2(10, 5, "Keep", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY));
    for i in 0..6_250u64 {
        records.push(make_mft_v2(
            1_000 + i,
            10,
            &format!("entry_{i:05}.dat"),
            512,
            4096,
            K_FILE_ATTRIBUTE_ARCHIVE,
        ));
    }
    assert!(pipe.apply_mft_batch_v2(vol_id, &records));
    assert!(pipe.mark_scan_complete(vol_id));
    assert!(pipe.rebuild_compact_index(Some(&cache_path)));
    assert!(!pipe.compact_refresh_due(1));

    // 1. Large unchanged volume exceeding resident budget: stays bounded, spills, 0 WAL writes,
    //    0 compact invalidations, all entries preserved, 0 leftover temp files.
    let wal_before = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
    pipe.begin_reconciliation_pass(vol_id);
    for batch in records.chunks(1024) {
        assert!(pipe.apply_mft_batch_v2(vol_id, batch));
    }
    assert_eq!(
        pipe.finish_reconciliation_pass(vol_id),
        ReconciliationPassOutcome::Completed
    );
    let wal_after = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
    assert_eq!(
        wal_after.saturating_sub(wal_before),
        0,
        "unchanged spilled pass must perform zero durable writes"
    );
    assert!(
        !pipe.compact_refresh_due(1),
        "unchanged spilled pass must not invalidate compact index"
    );
    let diag = pipe
        .last_reconciliation_diagnostics(vol_id)
        .expect("diagnostics");
    assert!(diag.seen_peak_resident_bytes <= 4096);
    assert!(diag.seen_spill_count > 0);
    assert_eq!(diag.committed_total_ids, 0);
    assert_eq!(
        pipe.get_volume_metadata(vol_id).unwrap().entry_count,
        records.len() as u64
    );

    // 2. Paused sweep between chunk 0 (5000 removals) and chunk 1 (1200 removals):
    //    compact, live, and projection queries all exclude chunk-0 removals immediately,
    //    and an unrelated foreground USN insert completes BEFORE chunk 1 resumes!
    pipe.begin_reconciliation_pass(vol_id);
    // Keep root, Keep dir, and 50 files (`entry_00000.dat`..`entry_00049.dat`).
    assert!(pipe.apply_mft_batch_v2(vol_id, &records[..52]));

    let paused = Arc::new(AtomicBool::new(false));
    let resume = Arc::new(AtomicBool::new(false));
    let p_flag = Arc::clone(&paused);
    let r_flag = Arc::clone(&resume);
    pipe.set_reconciliation_chunk_committed_hook(Some(Arc::new(move |_, chunk_idx, _| {
        if chunk_idx == 0 {
            p_flag.store(true, Ordering::Release);
            let deadline = Instant::now() + Duration::from_secs(5);
            while !r_flag.load(Ordering::Acquire) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
            }
        }
    })));

    let fin_pipe = Arc::clone(&pipe);
    let fin_handle = thread::spawn(move || fin_pipe.finish_reconciliation_pass(vol_id));

    let wait_t0 = Instant::now();
    while !paused.load(Ordering::Acquire) && wait_t0.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(1));
    }
    assert!(paused.load(Ordering::Acquire));

    // `entry_00050.dat` (FRN 1050) was the very first removed entry in chunk 0.
    let probe_req = IndexedSearchRequest {
        request_id: 401,
        scope: 3,
        sort_field: 0,
        descending: false,
        max_results: 10,
        query: to_u16("entry_00050.dat"),
        scope_path: Vec::new(),
    };
    let compact_or_default = pipe.search_indexed(&probe_req, None, None);
    assert!(
        compact_or_default.candidates.is_empty(),
        "compact/default query must exclude committed chunk-0 removal during pause"
    );
    let mut live_timings = SearchTimings {
        detailed_diagnostics: true,
        ..Default::default()
    };
    let live_resp = pipe.search_indexed(&probe_req, Some(&mut live_timings), None);
    assert!(live_resp.candidates.is_empty());
    let mut proj_timings = SearchTimings {
        projection_only: true,
        ..Default::default()
    };
    let proj_resp = pipe.search_indexed(&probe_req, Some(&mut proj_timings), None);
    assert!(proj_resp.candidates.is_empty());

    // Unrelated foreground writer progresses while chunk 1 is paused.
    let fg_name = to_u16("concurrent_fg_entry.txt");
    assert!(pipe.apply_usn_batch_v2(
        vol_id,
        &[UsnDeltaV2 {
            fixed: UsnDeltaFixedV2 {
                usn: 77,
                file_reference_number: 888_888,
                parent_file_reference_number: 10,
                reason: 0x100,
                field_mask: K_USN_FIELD_MASK_ALL,
                size_bytes: 256,
                file_attributes: K_FILE_ATTRIBUTE_ARCHIVE,
                file_name_length_chars: fg_name.len() as u16,
                ..Default::default()
            },
            file_name: fg_name,
        }],
    ));

    resume.store(true, Ordering::Release);
    assert_eq!(
        fin_handle.join().expect("finish join"),
        ReconciliationPassOutcome::Completed
    );
    pipe.set_reconciliation_chunk_committed_hook(None);

    // Final count = 52 kept + 1 concurrent foreground insert = 53.
    assert_eq!(pipe.get_volume_metadata(vol_id).unwrap().entry_count, 53);
    let fg_resp = pipe.search_indexed(
        &IndexedSearchRequest {
            request_id: 402,
            query: to_u16("concurrent_fg_entry.txt"),
            ..probe_req
        },
        None,
        None,
    );
    assert_eq!(fg_resp.candidates.len(), 1);

    let leftover_tmp = std::fs::read_dir(tmp.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("fastfiles.recon.")
        })
        .count();
    assert_eq!(leftover_tmp, 0);
    pipe.close();
}
