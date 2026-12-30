//! Gate 2 C3 empirical concurrency, persistence, crawler & UI-server probes for `ff-engine`.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::process::{Command, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering, fence};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use ff_engine::background_crawler::BackgroundVolumeCrawler;
use ff_engine::degraded_enumerator::{EnumerationStatus, enumerate_directory_degraded_str};
use ff_engine::directory_watcher::DirectoryWatcher;
use ff_engine::index_pipeline::{IndexPipeline, SearchPhase, SearchTestHooks};
use ff_engine::privileged_connection::PrivilegedConnection;
use ff_engine::snapshot_publisher::SnapshotPublisher;
use ff_engine::ui_server::UiServer;
use ff_engine::volume_identity::resolve_volume_key_for_drive_letter;
use ff_engine::volume_session_manager::VolumeSessionManager;
use ff_indexstore::identity::{FileId, VolumeKey, VolumeRowId};
use ff_ipc::handle::OwnedHandle;
use ff_ipc::pipe_framing::{FrameReadStatus, PipeFraming, ReceivedFrame};
use ff_protocol::records::{
    K_USN_FIELD_ALLOCATED_SIZE_BYTES, K_USN_FIELD_MASK_ALL, K_USN_FIELD_MASK_V2, MftRecordFixedV2,
    MftRecordV2, UsnDeltaFixedV2, UsnDeltaFixedV3, UsnDeltaV2, UsnDeltaV3,
};
use ff_protocol::settings::VolumeSetting;
use ff_protocol::snapshot_format::{
    SnapshotDirectory, SnapshotSharedHeader, is_snapshot_format_compatible, parse_snapshot,
};
use ff_protocol::ui_protocol::{
    CancelIndexedSearchPayload, FolderAggregateResultV2Payload, FolderAggregateStatus,
    IndexedSearchRequest, IndexedSearchResponse, IndexedSearchStatus, RequestDirectoryPayload,
    RequestFolderAggregatePayload, RequestStorageSnapshot, SetIndexingPausedPayload,
    StorageSnapshotReady, StorageSnapshotStatus, SubscribeAckPayload, UiMessageType,
    parse_indexed_search_response_v2, parse_storage_snapshot_ready,
    serialize_indexed_search_request, serialize_request_storage_snapshot,
};
use tempfile::TempDir;
use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_NO_RECALL,
    FILE_FLAG_OVERLAPPED, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileInformationByHandle, OPEN_EXISTING,
};
use windows_sys::Win32::System::Memory::{
    FILE_MAP_READ, MEMORY_BASIC_INFORMATION, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile,
    VirtualQuery,
};
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowThreadProcessId, SMTO_BLOCK, SendMessageTimeoutW,
    WM_ENDSESSION, WM_QUERYENDSESSION,
};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn ProcessIdToSessionId(dw_process_id: u32, p_session_id: *mut u32) -> i32;
}

const K_FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const K_FILE_ATTRIBUTE_ARCHIVE: u32 = 0x0000_0020;
const K_USN_REASON_FILE_CREATE: u32 = 0x0000_0100;
const K_USN_REASON_DATA_EXTEND: u32 = 0x0000_0002;
const K_USN_REASON_FILE_DELETE: u32 = 0x0000_0200;

static SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_token(tag: &str) -> String {
    format!(
        "{tag}_{}_{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

fn current_session_id() -> u32 {
    let mut sid = 0u32;
    // SAFETY: `GetCurrentProcessId` takes no parameters and `sid` is stack storage.
    let ok = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut sid) };
    assert_ne!(ok, 0);
    sid
}

fn to_u16(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn to_wide_nul(s: &str) -> Vec<u16> {
    let mut v = to_u16(s);
    v.push(0);
    v
}

fn make_mft_v2(
    frn: u64,
    parent_frn: u64,
    name: &str,
    size_bytes: u64,
    alloc_bytes: u64,
    attrs: u32,
) -> MftRecordV2 {
    let u16_name = to_u16(name);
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
            file_name_length_chars: u16_name.len() as u16,
        },
        file_name: u16_name,
    }
}

fn connect_pipe_client(pipe_name: &str) -> OwnedHandle {
    let wide = to_wide_nul(pipe_name);
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        // SAFETY: `wide` is NUL-terminated UTF-16.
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
        // SAFETY: `CreateFileW` returns a newly opened handle or `INVALID_HANDLE_VALUE`.
        if let Some(h) = unsafe { OwnedHandle::from_raw(raw) } {
            return h;
        }
        assert!(
            Instant::now() < deadline,
            "timed out connecting to pipe {pipe_name}"
        );
        thread::sleep(Duration::from_millis(15));
    }
}

fn read_ui_frame_timeout(client: &OwnedHandle, timeout: Duration) -> Option<ReceivedFrame> {
    let deadline = Instant::now() + timeout;
    let (status, frame) = PipeFraming::read_frame_overlapped_detailed_with_validator(
        client,
        None,
        Some(deadline),
        ff_protocol::frame::validate_ui_frame,
    );
    match status {
        FrameReadStatus::Ok => frame,
        _ => None,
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
    // SAFETY: `wide` is NUL-terminated UTF-16.
    let mapping = unsafe { OpenFileMappingW(FILE_MAP_READ, 0, wide.as_ptr()) };
    if mapping.is_null() {
        return None;
    }
    // SAFETY: `mapping` is a valid file mapping handle.
    let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0) };
    if view.Value.is_null() {
        // SAFETY: `mapping` is owned by this function.
        unsafe {
            let _ = CloseHandle(mapping);
        }
        return None;
    }
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: `view.Value` is valid and `mbi` is stack-allocated.
    let queried = unsafe {
        VirtualQuery(
            view.Value,
            &raw mut mbi,
            size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    } == size_of::<MEMORY_BASIC_INFORMATION>();

    let mut parsed = None;
    if queried && mbi.RegionSize >= SnapshotSharedHeader::WIRE_SIZE {
        // SAFETY: `view.Value` is mapped read-only for `mbi.RegionSize` bytes.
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

    // SAFETY: `view` and `mapping` are owned here.
    unsafe {
        let _ = UnmapViewOfFile(view);
        let _ = CloseHandle(mapping);
    }
    parsed
}

struct UiHarness {
    pipeline: Arc<IndexPipeline>,
    snapshot_publisher: Arc<SnapshotPublisher>,
    watcher: Arc<DirectoryWatcher>,
    _conn: Arc<PrivilegedConnection>,
    _vm: Arc<VolumeSessionManager>,
    _crawler: Arc<BackgroundVolumeCrawler>,
    server: Arc<UiServer>,
    pipe_name: String,
}

impl UiHarness {
    fn start(tag: &str, pipeline: Arc<IndexPipeline>) -> Self {
        let sid = current_session_id();
        let tok = unique_token(tag);
        let pipe_name = format!(r"\\.\pipe\FastFiles.C3.{tok}");
        let snap_prefix = format!(r"Local\FastFiles.C3Snap.{tok}");

        let snapshot_publisher = Arc::new(SnapshotPublisher::new());
        assert!(snapshot_publisher.start(sid, Some(&snap_prefix)));
        let watcher = Arc::new(DirectoryWatcher::new());
        let conn = Arc::new(PrivilegedConnection::new());
        let vm = Arc::new(VolumeSessionManager::new(
            Arc::clone(&conn),
            Arc::clone(&pipeline),
        ));
        let crawler = Arc::new(BackgroundVolumeCrawler::new(
            Arc::clone(&pipeline),
            Arc::clone(&vm),
        ));
        let server = Arc::new(UiServer::new(
            Arc::clone(&pipeline),
            Arc::clone(&snapshot_publisher),
            Arc::clone(&watcher),
            Arc::clone(&vm),
            Arc::clone(&crawler),
        ));
        assert!(server.start(sid, Some(&pipe_name)));
        Self {
            pipeline,
            snapshot_publisher,
            watcher,
            _conn: conn,
            _vm: vm,
            _crawler: crawler,
            server,
            pipe_name,
        }
    }
}

impl Drop for UiHarness {
    fn drop(&mut self) {
        self.server.stop();
        self.watcher.unwatch_all();
        self.snapshot_publisher.stop();
        self.pipeline.close();
    }
}

// ---------------------------------------------------------------------------
// 1. Multi-threaded stress on IndexPipeline
// ---------------------------------------------------------------------------

#[test]
fn c3_index_pipeline_multithreaded_stress_zero_deadlocks_no_stale_results_monotonic_diagnostics() {
    let tmp = TempDir::new().expect("tempdir");
    let db_utf8 = tmp.path().join("stress.db").to_string_lossy().into_owned();
    let pipeline = Arc::new(IndexPipeline::new());
    assert!(pipeline.open(&db_utf8, None));

    let v1 = pipeline.resolve_volume(&VolumeKey::new([0xA1; 16], 0x1111_2222));
    let v2 = pipeline.resolve_volume(&VolumeKey::new([0xA2; 16], 0x3333_4444));
    assert!(v1.0 > 0 && v2.0 > 0);
    assert!(pipeline.set_volume_available(v1, true, 1));
    assert!(pipeline.set_volume_available(v2, true, 1));
    pipeline.set_volume_rules(
        v1,
        VolumeSetting {
            key: r"Y:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );
    pipeline.set_volume_rules(
        v2,
        VolumeSetting {
            key: r"Z:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );

    let mut b1 = vec![
        make_mft_v2(5, 5, "Y:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
        make_mft_v2(10, 5, "StableDir", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
        make_mft_v2(20, 5, "ChurnDir", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
    ];
    for i in 100..300u64 {
        b1.push(make_mft_v2(
            i,
            10,
            &format!("stress_anchor_{i:04}.dat"),
            1000 + i,
            4096,
            K_FILE_ATTRIBUTE_ARCHIVE,
        ));
    }
    assert!(pipeline.apply_mft_batch_v2(v1, &b1));
    assert!(pipeline.mark_scan_complete(v1));

    let mut b2 = vec![
        make_mft_v2(5, 5, "Z:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
        make_mft_v2(10, 5, "OtherDir", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
    ];
    for i in 100..200u64 {
        b2.push(make_mft_v2(
            i,
            10,
            &format!("stress_anchor_v2_{i:04}.dat"),
            2000 + i,
            8192,
            K_FILE_ATTRIBUTE_ARCHIVE,
        ));
    }
    assert!(pipeline.apply_mft_batch_v2(v2, &b2));
    assert!(pipeline.mark_scan_complete(v2));

    let stop = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(8));
    let total_reader_calls = Arc::new(AtomicU64::new(0));

    // Track strict create/delete barrier: deleted FRNs in `tombstoned_before`
    // are committed BEFORE we record them, so any search started AFTER cannot return them.
    let last_committed_deleted_frn = Arc::new(AtomicU64::new(0));
    let last_committed_created_frn = Arc::new(AtomicU64::new(0));

    let mut handles = Vec::new();

    // 4 search + aggregate reader threads.
    for tid in 0..4u64 {
        let p = Arc::clone(&pipeline);
        let stop_f = Arc::clone(&stop);
        let bar = Arc::clone(&barrier);
        let calls = Arc::clone(&total_reader_calls);
        let del_high = Arc::clone(&last_committed_deleted_frn);
        handles.push(thread::spawn(move || {
            bar.wait();
            let mut seq = 1u64;
            while !stop_f.load(Ordering::Acquire) {
                let del_snapshot = del_high.load(Ordering::Acquire);
                let (scope, scope_path, query, sort_field) = match seq % 4 {
                    0 => (3u8, "", "stress_anchor_", 0u8),
                    1 => (1u8, r"Y:\StableDir", "stress_anchor_", 6u8), // SortField::AllocatedSize
                    2 => (0u8, r"Y:\StableDir", "ondisk:>=4096", 6u8),
                    _ => (3u8, "", r#"regex:"^stress_anchor_\d+\.dat$""#, 0u8),
                };
                let req = IndexedSearchRequest {
                    request_id: (tid + 1) * 1_000_000 + seq,
                    scope,
                    sort_field,
                    descending: seq % 2 == 1,
                    max_results: 64,
                    query: to_u16(query),
                    scope_path: to_u16(scope_path),
                };
                let resp = p.search_indexed(&req, None, None);
                calls.fetch_add(1, Ordering::Relaxed);
                if resp.status != IndexedSearchStatus::Completed {
                    let diag = p.get_read_plane_diagnostics();
                    panic!(
                        "reader {tid} seq {seq} got {:?} (query={query}, scope={scope}); diag={diag:?}",
                        resp.status
                    );
                }
                assert!(
                    !resp.candidates.is_empty(),
                    "reader {tid} seq {seq} returned empty for anchors"
                );

                // Search for churn items: anything <= del_snapshot MUST NOT appear.
                let churn_req = IndexedSearchRequest {
                    request_id: (tid + 1) * 1_000_000 + seq + 500_000,
                    scope: 3,
                    sort_field: 0,
                    descending: false,
                    max_results: 256,
                    query: to_u16("churn_tok_"),
                    scope_path: Vec::new(),
                };
                let churn_resp = p.search_indexed(&churn_req, None, None);
                calls.fetch_add(1, Ordering::Relaxed);
                if churn_resp.status != IndexedSearchStatus::Completed {
                    let diag = p.get_read_plane_diagnostics();
                    panic!(
                        "churn_resp reader {tid} seq {seq} got {:?}; diag={diag:?}",
                        churn_resp.status
                    );
                }
                for cand in &churn_resp.candidates {
                    assert!(
                        cand.id > del_snapshot,
                        "STALE RESULT: returned deleted FRN {} <= committed delete watermark {}",
                        cand.id,
                        del_snapshot
                    );
                }

                // Folder aggregate on StableDir must always remain >= 200 items.
                let agg = p
                    .get_folder_aggregate(v1, FileId::from_ntfs(10))
                    .expect("StableDir aggregate must stay available");
                assert_eq!(agg.item_count, 200);
                assert_eq!(agg.total_allocated_size_bytes, 200 * 4096);

                seq += 1;
            }
        }));
    }

    // 2 USN writer threads: thread A creates & updates & deletes in ChurnDir (FRNs 10_000..),
    // thread B updates metadata on v2 (FRNs 100..199).
    {
        let p = Arc::clone(&pipeline);
        let stop_f = Arc::clone(&stop);
        let bar = Arc::clone(&barrier);
        let del_high = Arc::clone(&last_committed_deleted_frn);
        let cre_high = Arc::clone(&last_committed_created_frn);
        handles.push(thread::spawn(move || {
            bar.wait();
            let mut next_frn = 10_000u64;
            let mut next_del = 10_000u64;
            while !stop_f.load(Ordering::Acquire) {
                let mut batch = Vec::with_capacity(4);
                for _ in 0..3 {
                    let frn = next_frn;
                    next_frn += 1;
                    let name = to_u16(&format!("churn_tok_{frn}.tmp"));
                    batch.push(UsnDeltaV3 {
                        fixed: UsnDeltaFixedV3 {
                            usn: frn,
                            file_reference_number: frn,
                            parent_file_reference_number: 20,
                            reason: K_USN_REASON_FILE_CREATE,
                            timestamp: frn,
                            creation_time: 100,
                            last_modified_time: 200,
                            last_access_time: 300,
                            size_bytes: 512,
                            allocated_size_bytes: 4096,
                            file_attributes: K_FILE_ATTRIBUTE_ARCHIVE,
                            field_mask: K_USN_FIELD_MASK_ALL,
                            file_name_length_chars: name.len() as u16,
                        },
                        file_name: name,
                    });
                }
                assert!(p.apply_usn_batch_v3(v1, &batch));
                cre_high.store(next_frn - 1, Ordering::Release);

                if next_del + 1 < next_frn {
                    let del_frn = next_del;
                    next_del += 1;
                    let del = UsnDeltaV3 {
                        fixed: UsnDeltaFixedV3 {
                            usn: next_frn + 100_000,
                            file_reference_number: del_frn,
                            parent_file_reference_number: 20,
                            reason: K_USN_REASON_FILE_DELETE,
                            timestamp: del_frn,
                            creation_time: 0,
                            last_modified_time: 0,
                            last_access_time: 0,
                            size_bytes: 0,
                            allocated_size_bytes: 0,
                            file_attributes: K_FILE_ATTRIBUTE_ARCHIVE,
                            field_mask: 0,
                            file_name_length_chars: 0,
                        },
                        file_name: Vec::new(),
                    };
                    assert!(p.apply_usn_batch_v3(v1, &[del]));
                    del_high.store(del_frn, Ordering::Release);
                }
                thread::sleep(Duration::from_millis(1));
            }
        }));
    }

    {
        let p = Arc::clone(&pipeline);
        let stop_f = Arc::clone(&stop);
        let bar = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            bar.wait();
            let mut step = 1u64;
            while !stop_f.load(Ordering::Acquire) {
                let target_frn = 100 + (step % 100);
                let u = UsnDeltaV2 {
                    fixed: UsnDeltaFixedV2 {
                        usn: 200_000 + step,
                        file_reference_number: target_frn,
                        parent_file_reference_number: 10,
                        reason: K_USN_REASON_DATA_EXTEND,
                        timestamp: 300 + step,
                        creation_time: 100,
                        last_modified_time: 200 + step,
                        last_access_time: 300,
                        size_bytes: 2000 + target_frn,
                        file_attributes: K_FILE_ATTRIBUTE_ARCHIVE,
                        field_mask: K_USN_FIELD_MASK_V2 & !K_USN_FIELD_ALLOCATED_SIZE_BYTES,
                        file_name_length_chars: 0,
                    },
                    file_name: Vec::new(),
                };
                assert!(p.apply_usn_batch_v2(v2, &[u]));
                step += 1;
                thread::sleep(Duration::from_millis(1));
            }
        }));
    }

    // 1 residency/rebuild thread cycling evict_volume + rebuild_all + memory diagnostics check.
    {
        let p = Arc::clone(&pipeline);
        let stop_f = Arc::clone(&stop);
        let bar = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            bar.wait();
            let mut prev_diag = p.get_read_plane_diagnostics();
            let mut prev_mem = p.get_projection_memory_diagnostics();
            let mut iter = 0u64;
            while !stop_f.load(Ordering::Acquire) {
                match iter % 3 {
                    0 => p.unload_volume_from_projection(v1),
                    1 => p.unload_volume_from_projection(v2),
                    _ => p.rebuild_all(|_| {}),
                }
                let diag = p.get_read_plane_diagnostics();
                assert!(diag.query_visible_epoch >= prev_diag.query_visible_epoch);
                assert!(diag.dependency_set_epoch >= prev_diag.dependency_set_epoch);
                assert!(diag.completed_searches >= prev_diag.completed_searches);
                assert!(diag.generation_restarts >= prev_diag.generation_restarts);
                assert!(diag.durable_fallbacks >= prev_diag.durable_fallbacks);
                assert!(diag.peak_searches >= prev_diag.peak_searches);
                assert!(diag.peak_durable_readers >= prev_diag.peak_durable_readers);
                prev_diag = diag;

                let mem = p.get_projection_memory_diagnostics();
                assert!(mem.subtree_eviction_count >= prev_mem.subtree_eviction_count);
                prev_mem = mem;

                iter += 1;
                thread::sleep(Duration::from_millis(8));
            }
        }));
    }

    barrier.wait();
    thread::sleep(Duration::from_millis(900));
    stop.store(true, Ordering::Release);
    for h in handles {
        h.join().expect("stress worker joined without panic");
    }

    let final_diag = pipeline.get_read_plane_diagnostics();
    assert_eq!(final_diag.active_searches, 0);
    assert_eq!(final_diag.active_durable_readers, 0);
    assert_eq!(final_diag.unavailable_searches, 0);
    assert_eq!(
        final_diag.completed_searches,
        total_reader_calls.load(Ordering::Relaxed)
    );
    assert!(final_diag.peak_searches >= 1);

    // Final parity check after rebuild_all.
    pipeline.rebuild_all(|_| {});
    let del_wm = last_committed_deleted_frn.load(Ordering::Acquire);
    let cre_wm = last_committed_created_frn.load(Ordering::Acquire);
    let expected_surviving = cre_wm.saturating_sub(del_wm);
    let churn_agg = pipeline
        .get_folder_aggregate(v1, FileId::from_ntfs(20))
        .expect("ChurnDir aggregate");
    assert_eq!(churn_agg.item_count, expected_surviving);

    pipeline.close();
}

// ---------------------------------------------------------------------------
// 2. SnapshotPublisher concurrent reader vs writer torn-read check
// ---------------------------------------------------------------------------

#[test]
fn c3_snapshot_publisher_concurrent_readers_vs_writer_zero_torn_reads() {
    let sid = current_session_id();
    let prefix = format!(r"Local\FastFiles.C3Torn.{}", unique_token("torn"));
    let publisher = Arc::new(SnapshotPublisher::new());
    assert!(publisher.start(sid, Some(&prefix)));

    let stop = Arc::new(AtomicBool::new(false));
    let successful_parses = Arc::new(AtomicU64::new(0));
    let barrier = Arc::new(Barrier::new(5));

    let mut readers = Vec::new();
    for _ in 0..4 {
        let p = Arc::clone(&publisher);
        let stop_f = Arc::clone(&stop);
        let ok_cnt = Arc::clone(&successful_parses);
        let bar = Arc::clone(&barrier);
        readers.push(thread::spawn(move || {
            bar.wait();
            while !stop_f.load(Ordering::Acquire) {
                let sec = p.current_section_name();
                if sec.is_empty() {
                    continue;
                }
                let gen_from_name = sec
                    .rsplit_once('.')
                    .and_then(|(_, g)| g.parse::<u64>().ok())
                    .unwrap_or(0);
                if gen_from_name <= 1 {
                    continue;
                }
                if let Some(snap) = read_mapped_snapshot_section(&sec, gen_from_name) {
                    let dir = snap
                        .get(&to_u16(r"C:\Torn"))
                        .expect("C:\\Torn present in mapped snapshot");
                    let expected_len = ((gen_from_name % 17) + 1) as usize;
                    assert_eq!(
                        dir.entries.len(),
                        expected_len,
                        "torn entry count for gen {gen_from_name}"
                    );
                    for (idx, e) in dir.entries.iter().enumerate() {
                        assert_eq!(
                            e.name,
                            to_u16(&format!("item_{gen_from_name}_{idx:02}.dat")),
                            "torn entry name in gen {gen_from_name}"
                        );
                        assert_eq!(
                            e.size_bytes,
                            gen_from_name * 1000 + idx as u64,
                            "torn size in gen {gen_from_name}"
                        );
                    }
                    ok_cnt.fetch_add(1, Ordering::Relaxed);
                }
            }
        }));
    }

    barrier.wait();
    for step in 2..=200u64 {
        let mut map = BTreeMap::new();
        let count = (step % 17) + 1;
        let mut entries = Vec::with_capacity(count as usize);
        for idx in 0..count {
            entries.push(ff_protocol::snapshot_format::SnapshotDirectoryEntry {
                name: to_u16(&format!("item_{step}_{idx:02}.dat")),
                is_directory: false,
                size_bytes: step * 1000 + idx,
                allocated_size_bytes: 4096,
                allocated_size_known: true,
                attributes: K_FILE_ATTRIBUTE_ARCHIVE,
                ..Default::default()
            });
        }
        map.insert(
            to_u16(r"C:\Torn"),
            SnapshotDirectory {
                status: ff_protocol::snapshot_format::DirectoryEnumerationStatus::Success,
                entries,
                ..Default::default()
            },
        );
        let gen_id = publisher.publish(&map, None);
        assert_eq!(gen_id, step);
    }

    stop.store(true, Ordering::Release);
    for h in readers {
        h.join().expect("reader thread joined");
    }
    assert!(successful_parses.load(Ordering::Relaxed) >= 4);
    publisher.stop();
}

// ---------------------------------------------------------------------------
// 3. DirectoryWatcher rapid create/modify/delete burst coalescing
// ---------------------------------------------------------------------------

#[test]
fn c3_directory_watcher_burst_coalescing_and_final_state_convergence() {
    let tmp = TempDir::new().expect("tempdir");
    let dir = tmp.path().join("burst");
    fs::create_dir_all(&dir).unwrap();
    let dir_str = dir.to_string_lossy().into_owned();
    let dir_u16 = to_u16(&dir_str);

    let watcher = DirectoryWatcher::new();
    let callbacks = Arc::new(AtomicUsize::new(0));
    let cb_clone = Arc::clone(&callbacks);
    assert!(watcher.watch(
        &dir_u16,
        Arc::new(move |_| {
            cb_clone.fetch_add(1, Ordering::Release);
        }),
        false,
    ));

    // Anchor the 75ms coalesce window with one event, then let it settle.
    fs::write(dir.join("anchor.txt"), b"0").unwrap();
    let settle_deadline = Instant::now() + Duration::from_secs(2);
    while callbacks.load(Ordering::Acquire) == 0 && Instant::now() < settle_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(callbacks.load(Ordering::Acquire) >= 1);
    thread::sleep(Duration::from_millis(120));
    callbacks.store(0, Ordering::Release);

    // Burst: 40 creates + 40 modifies + 39 deletes (< 75ms).
    for i in 0..40u32 {
        let p = dir.join(format!("burst_{i:02}.txt"));
        fs::write(&p, b"init").unwrap();
        fs::write(&p, b"modified_payload").unwrap();
        if i < 39 {
            fs::remove_file(&p).unwrap();
        }
    }

    // Wait past 75ms coalesce window so trailing notification dispatches.
    thread::sleep(Duration::from_millis(250));
    let fired = callbacks.load(Ordering::Acquire);
    assert!(fired >= 1, "expected at least 1 coalesced callback");
    assert!(
        fired <= 15,
        "expected heavy coalescing for 119 filesystem ops, got {fired} callbacks"
    );

    let listed = enumerate_directory_degraded_str(&dir_str);
    assert_eq!(listed.status, EnumerationStatus::Success);
    let names: HashSet<String> = listed
        .entries
        .iter()
        .map(|e| String::from_utf16_lossy(&e.name))
        .collect();
    assert_eq!(names.len(), 2);
    assert!(names.contains("anchor.txt"));
    assert!(names.contains("burst_39.txt"));

    watcher.unwatch_all();
}

// ---------------------------------------------------------------------------
// 4. UiServer multi-client concurrency (with distinct request_ids)
// ---------------------------------------------------------------------------

#[test]
fn c3_uiserver_multi_client_concurrent_requests_unique_ids() {
    let tmp = TempDir::new().expect("tempdir");
    let db_utf8 = tmp
        .path()
        .join("ui_multi.db")
        .to_string_lossy()
        .into_owned();
    let browse_dir = tmp.path().join("browse");
    fs::create_dir_all(&browse_dir).unwrap();
    fs::write(browse_dir.join("hello.txt"), b"hi").unwrap();
    let browse_u16 = to_u16(&browse_dir.to_string_lossy());

    let pipeline = Arc::new(IndexPipeline::new());
    assert!(pipeline.open(&db_utf8, None));
    let vol_id = pipeline.resolve_volume(&VolumeKey::new([0xB1; 16], 0x5555_6666));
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
            make_mft_v2(10, 5, "Docs", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(
                11,
                10,
                "multi_client_doc.pdf",
                2048,
                4096,
                K_FILE_ATTRIBUTE_ARCHIVE
            ),
        ],
    ));
    assert!(pipeline.mark_scan_complete(vol_id));

    let harness = UiHarness::start("multi", Arc::clone(&pipeline));
    let barrier = Arc::new(Barrier::new(4));
    let mut client_threads = Vec::new();

    for cid in 0..4u64 {
        let pipe = harness.pipe_name.clone();
        let b_u16 = browse_u16.clone();
        let bar = Arc::clone(&barrier);
        client_threads.push(thread::spawn(move || {
            let client = connect_pipe_client(&pipe);
            let deadline = Instant::now() + Duration::from_secs(8);
            assert!(PipeFraming::write_frame_overlapped(
                &client,
                UiMessageType::Subscribe.to_u16(),
                &[],
                None,
                Some(deadline),
            ));

            // Wait for SubscribeAck
            let mut got_ack = false;
            for _ in 0..8 {
                let msg = read_ui_frame_timeout(&client, Duration::from_secs(3))
                    .expect("expected frame after Subscribe");
                if msg.header.message_type == UiMessageType::SubscribeAck.to_u16() {
                    let _ = SubscribeAckPayload::decode(&msg.payload).unwrap();
                    got_ack = true;
                    break;
                }
            }
            assert!(got_ack);
            bar.wait();

            let base_id = (cid + 1) * 1000;
            // Send RequestDirectory + RequestIndexedSearch + RequestStorageSnapshot
            let req_dir = RequestDirectoryPayload { path: b_u16 };
            assert!(PipeFraming::write_frame_overlapped(
                &client,
                UiMessageType::RequestDirectory.to_u16(),
                &req_dir.encode().unwrap(),
                None,
                Some(deadline),
            ));
            let sreq = IndexedSearchRequest {
                request_id: base_id + 1,
                scope: 3,
                sort_field: 0,
                descending: false,
                max_results: 16,
                query: to_u16("multi_client_doc"),
                scope_path: Vec::new(),
            };
            assert!(PipeFraming::write_frame_overlapped(
                &client,
                UiMessageType::RequestIndexedSearch.to_u16(),
                &serialize_indexed_search_request(&sreq).unwrap(),
                None,
                Some(deadline),
            ));
            let ss_req = RequestStorageSnapshot {
                request_id: base_id + 2,
                scope_path: to_u16(r"Z:\"),
            };
            assert!(PipeFraming::write_frame_overlapped(
                &client,
                UiMessageType::RequestStorageSnapshot.to_u16(),
                &serialize_request_storage_snapshot(&ss_req).unwrap(),
                None,
                Some(deadline),
            ));

            let mut got_search = false;
            let mut got_storage = false;
            let wait_until = Instant::now() + Duration::from_secs(5);
            while !(got_search && got_storage) && Instant::now() < wait_until {
                if let Some(msg) = read_ui_frame_timeout(&client, Duration::from_secs(2)) {
                    if msg.header.message_type == UiMessageType::IndexedSearchResultV2.to_u16() {
                        let r = parse_indexed_search_response_v2(&msg.payload).unwrap();
                        if r.request_id == base_id + 1 {
                            assert_eq!(r.status, IndexedSearchStatus::Completed);
                            assert_eq!(r.candidates.len(), 1);
                            got_search = true;
                        }
                    } else if msg.header.message_type
                        == UiMessageType::StorageSnapshotReady.to_u16()
                    {
                        let r = parse_storage_snapshot_ready(&msg.payload).unwrap();
                        if r.request_id == base_id + 2 {
                            assert_eq!(r.status, StorageSnapshotStatus::Ready);
                            got_storage = true;
                        }
                    }
                }
            }
            assert!(got_search, "client {cid} missing search result");
            assert!(got_storage, "client {cid} missing storage snapshot");
        }));
    }

    for h in client_threads {
        h.join().expect("client thread succeeded");
    }
    drop(harness);
}

// ---------------------------------------------------------------------------
// 5. REPRODUCIBLE BUG PROBES (run explicitly or via cargo test -- --ignored)
// ---------------------------------------------------------------------------

#[test]
fn c3_probe_uiserver_reused_request_id_1_after_cancel_and_storage_snapshot() {
    let tmp = TempDir::new().expect("tempdir");
    let db_utf8 = tmp
        .path()
        .join("reused_id.db")
        .to_string_lossy()
        .into_owned();
    let pipeline = Arc::new(IndexPipeline::new());
    assert!(pipeline.open(&db_utf8, None));
    let vol_id = pipeline.resolve_volume(&VolumeKey::new([0xC1; 16], 0x7777_8888));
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
            make_mft_v2(10, 5, "Docs", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
            make_mft_v2(
                11,
                10,
                "reused_id_target.txt",
                1024,
                4096,
                K_FILE_ATTRIBUTE_ARCHIVE
            ),
        ],
    ));
    assert!(pipeline.mark_scan_complete(vol_id));

    let harness = UiHarness::start("reused_id", Arc::clone(&pipeline));
    let client = connect_pipe_client(&harness.pipe_name);
    let deadline = Instant::now() + Duration::from_secs(6);
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::Subscribe.to_u16(),
        &[],
        None,
        Some(deadline),
    ));
    let _ = read_ui_frame_timeout(&client, Duration::from_secs(2)).expect("SubscribeAck");

    // Probe A: CancelIndexedSearch(request_id = 1) then RequestIndexedSearch(request_id = 1).
    let work_entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    {
        let entered = Arc::clone(&work_entered);
        let rel = Arc::clone(&release);
        pipeline.set_search_test_hooks(SearchTestHooks {
            on_phase: Some(Arc::new(move |phase| {
                if phase == SearchPhase::WorkStarted {
                    entered.store(true, Ordering::Release);
                    let until = Instant::now() + Duration::from_secs(2);
                    while !rel.load(Ordering::Acquire) && Instant::now() < until {
                        thread::sleep(Duration::from_millis(5));
                    }
                }
            })),
            ..Default::default()
        });
    }

    let req1 = IndexedSearchRequest {
        request_id: 1,
        scope: 3,
        sort_field: 0,
        descending: false,
        max_results: 16,
        query: to_u16("reused_id_target"),
        scope_path: Vec::new(),
    };
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::RequestIndexedSearch.to_u16(),
        &serialize_indexed_search_request(&req1).unwrap(),
        None,
        Some(deadline),
    ));
    let hook_wait = Instant::now() + Duration::from_secs(2);
    while !work_entered.load(Ordering::Acquire) && Instant::now() < hook_wait {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(work_entered.load(Ordering::Acquire));

    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::CancelIndexedSearch.to_u16(),
        &CancelIndexedSearchPayload { request_id: 1 }.to_le_bytes(),
        None,
        Some(deadline),
    ));
    thread::sleep(Duration::from_millis(30));
    pipeline.set_search_test_hooks(SearchTestHooks::default());
    release.store(true, Ordering::Release);
    thread::sleep(Duration::from_millis(30));

    // Re-send RequestIndexedSearch with reused request_id = 1.
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::RequestIndexedSearch.to_u16(),
        &serialize_indexed_search_request(&req1).unwrap(),
        None,
        Some(deadline),
    ));
    let mut reused_search_reply: Option<IndexedSearchResponse> = None;
    let wait_until = Instant::now() + Duration::from_millis(500);
    while Instant::now() < wait_until {
        if let Some(msg) = read_ui_frame_timeout(&client, Duration::from_millis(200))
            && msg.header.message_type == UiMessageType::IndexedSearchResultV2.to_u16()
        {
            reused_search_reply = parse_indexed_search_response_v2(&msg.payload);
            break;
        }
    }
    eprintln!(
        "[PROBE A] reused RequestIndexedSearch(request_id=1) after CancelIndexedSearch(1) -> reply={reused_search_reply:?}"
    );

    // Probe B: RequestStorageSnapshot(request_id = 1) twice on same client.
    let ss1 = RequestStorageSnapshot {
        request_id: 1,
        scope_path: to_u16(r"Z:\"),
    };
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::RequestStorageSnapshot.to_u16(),
        &serialize_request_storage_snapshot(&ss1).unwrap(),
        None,
        Some(deadline),
    ));
    let mut first_ss: Option<StorageSnapshotReady> = None;
    for _ in 0..8 {
        if let Some(msg) = read_ui_frame_timeout(&client, Duration::from_secs(2))
            && msg.header.message_type == UiMessageType::StorageSnapshotReady.to_u16()
        {
            first_ss = parse_storage_snapshot_ready(&msg.payload);
            break;
        }
    }
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::RequestStorageSnapshot.to_u16(),
        &serialize_request_storage_snapshot(&ss1).unwrap(),
        None,
        Some(deadline),
    ));
    let mut second_ss: Option<StorageSnapshotReady> = None;
    for _ in 0..8 {
        if let Some(msg) = read_ui_frame_timeout(&client, Duration::from_secs(2))
            && msg.header.message_type == UiMessageType::StorageSnapshotReady.to_u16()
        {
            second_ss = parse_storage_snapshot_ready(&msg.payload);
            break;
        }
    }
    eprintln!(
        "[PROBE B] RequestStorageSnapshot(request_id=1) #1={:?} #2={:?}",
        first_ss.as_ref().map(|r| r.status),
        second_ss.as_ref().map(|r| r.status)
    );

    // Assert the observed bug conditions so we get exact empirical confirmation.
    assert!(
        reused_search_reply.is_some(),
        "BUG REPRODUCED: SearchCoordinator permanently ignores reused request_id=1 after CancelIndexedSearch(1)"
    );
    assert_eq!(
        second_ss.as_ref().map(|r| r.status),
        Some(StorageSnapshotStatus::Ready),
        "BUG REPRODUCED: StorageSnapshotPublisher fails reused request_id=1 with Failed due to ERROR_ALREADY_EXISTS"
    );
}

#[test]
fn c3_probe_engine_restart_persistence_without_rebuild_all_and_real_exe() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("fastfiles.db");
    let db_utf8 = db_path.to_string_lossy().into_owned();

    let vol_key = VolumeKey::new([0xD1; 16], 0x9988_7766);
    let vol_id: VolumeRowId;
    {
        let pipeline = IndexPipeline::new();
        assert!(pipeline.open(&db_utf8, None));
        vol_id = pipeline.resolve_volume(&vol_key);
        assert!(pipeline.set_volume_available(vol_id, true, 1));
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
                make_mft_v2(10, 5, "PersistedDir", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
                make_mft_v2(
                    11,
                    10,
                    "persisted_restart_file.txt",
                    4096,
                    4096,
                    K_FILE_ATTRIBUTE_ARCHIVE
                ),
            ],
        ));
        assert!(pipeline.mark_scan_complete(vol_id));
        pipeline.close();
    }

    // Sub-probe 1: Reopen IndexPipeline WITHOUT calling rebuild_all.
    {
        let reopened = IndexPipeline::new();
        assert!(reopened.open(&db_utf8, None));
        reopened.set_volume_rules(
            vol_id,
            VolumeSetting {
                key: r"Z:\".to_owned(),
                enabled: true,
                rules: Vec::new(),
            },
        );
        let has_entries = reopened.has_indexed_entries();
        let is_evicted = reopened.is_volume_evicted(vol_id);
        let agg_before_rebuild = reopened.get_folder_aggregate(vol_id, FileId::from_ntfs(10));
        let search_before_rebuild = reopened.search_indexed(
            &IndexedSearchRequest {
                request_id: 1,
                scope: 3,
                sort_field: 0,
                descending: false,
                max_results: 16,
                query: to_u16("persisted_restart_file"),
                scope_path: Vec::new(),
            },
            None,
            None,
        );
        eprintln!(
            "[PROBE RESTART-LIB] has_indexed_entries={has_entries}, is_volume_evicted={is_evicted}, \
             agg_before_rebuild={agg_before_rebuild:?}, search_before_rebuild_len={}",
            search_before_rebuild.candidates.len()
        );
        reopened.close();
    }

    // Sub-probe 2: Spawn the compiled FastFilesEngine.exe against pre-populated fastfiles.db.
    let exe_path = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("FastFilesEngine.exe");
    assert!(
        exe_path.exists(),
        "FastFilesEngine.exe missing at {exe_path:?}"
    );

    let tok = unique_token("exe_restart");
    let pipe_name = format!(r"\\.\pipe\FastFiles.C3Exe.{tok}");
    let snap_prefix = format!(r"Local\FastFiles.C3ExeSnap.{tok}");
    let pid = std::process::id().to_string();

    let mut child = Command::new(&exe_path)
        .env("LOCALAPPDATA", tmp.path())
        .args([
            "--ui-owned",
            &pid,
            "--data-dir",
            &tmp.path().to_string_lossy(),
            "--ui-pipe",
            &pipe_name,
            "--snapshot-prefix",
            &snap_prefix,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn FastFilesEngine.exe");

    let client = connect_pipe_client(&pipe_name);
    let deadline = Instant::now() + Duration::from_secs(6);
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::Subscribe.to_u16(),
        &[],
        None,
        Some(deadline),
    ));
    let _ = read_ui_frame_timeout(&client, Duration::from_secs(3)).expect("SubscribeAck");

    // Pause crawling immediately so background crawler doesn't interfere.
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::SetIndexingPaused.to_u16(),
        &SetIndexingPausedPayload {
            scope: 0,
            paused: true,
        }
        .to_le_bytes(),
        None,
        Some(deadline),
    ));

    // Query RequestFolderAggregate for persisted (vol_id, frn=10).
    let agg_req = RequestFolderAggregatePayload {
        request_id: 77,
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
    let mut agg_res: Option<FolderAggregateResultV2Payload> = None;
    for _ in 0..16 {
        if let Some(msg) = read_ui_frame_timeout(&client, Duration::from_secs(2))
            && msg.header.message_type == UiMessageType::FolderAggregateResultV2.to_u16()
        {
            agg_res = FolderAggregateResultV2Payload::decode(&msg.payload);
            break;
        }
    }
    eprintln!("[PROBE RESTART-EXE] RequestFolderAggregate on persisted DB -> {agg_res:?}");

    drop(client);
    let _ = child.kill();
    let _ = child.wait();

    let agg_res = agg_res.expect("received FolderAggregateResultV2");
    assert_eq!(
        agg_res.status,
        FolderAggregateStatus::Resolved,
        "BUG REPRODUCED (R5): FastFilesEngine.exe startup never calls IndexPipeline::rebuild_all(), returning {agg_res:?}"
    );
}

/// Windows tells only top-level windows that it is shutting down, and may end the process as soon as
/// the notice is answered, so by then the index must be closed.
#[test]
fn e13_windows_shutdown_closes_the_index_before_it_is_answered() {
    struct Engine(std::process::Child);
    impl Drop for Engine {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    struct Search {
        pid: u32,
        window: isize,
    }
    unsafe extern "system" fn find(window: *mut core::ffi::c_void, search: isize) -> i32 {
        // SAFETY: `search` is the `Search` that `EnumWindows` was given, alive during the call.
        let search = unsafe { &mut *(search as *mut Search) };
        let mut pid = 0u32;
        let mut class = [0u16; 64];
        // SAFETY: `pid` and `class` are writable, and the length passed is that of `class`.
        let len = unsafe {
            GetWindowThreadProcessId(window, &raw mut pid);
            GetClassNameW(window, class.as_mut_ptr(), class.len() as i32)
        };
        let name = String::from_utf16_lossy(&class[..len.max(0) as usize]);
        if pid == search.pid && name == "FastFilesEngineShutdownWindow" {
            search.window = window as isize;
            return 0;
        }
        1
    }

    let tmp = TempDir::new().expect("tempdir");
    let test_dir = std::env::current_exe().unwrap();
    let exe_path = test_dir.ancestors().nth(2).unwrap();
    let tok = unique_token("e13");
    let pipe_name = format!(r"\\.\pipe\FastFiles.E13.{tok}");
    let mut engine = Engine(
        Command::new(exe_path.join("FastFilesEngine.exe"))
            .env("LOCALAPPDATA", tmp.path())
            .args(["--ui-owned", &std::process::id().to_string()])
            .args(["--data-dir", &tmp.path().to_string_lossy()])
            .args(["--ui-pipe", &pipe_name])
            .args([
                "--snapshot-prefix",
                &format!(r"Local\FastFiles.E13Snap.{tok}"),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn FastFilesEngine.exe"),
    );
    // Without a client the engine would close by itself.
    let client = connect_pipe_client(&pipe_name);
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::Subscribe.to_u16(),
        &[],
        None,
        Some(Instant::now() + Duration::from_secs(6)),
    ));

    let mut search = Search {
        pid: engine.0.id(),
        window: 0,
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while search.window == 0 {
        assert!(Instant::now() < deadline, "no top-level window");
        // SAFETY: `search` outlives the call, and nothing else uses it meanwhile.
        unsafe { EnumWindows(Some(find), &raw mut search as isize) };
        thread::sleep(Duration::from_millis(20));
    }
    let wal = tmp.path().join("fastfiles.db-wal");
    assert!(wal.exists(), "the index is open");
    let send = |message: u32| {
        let mut answer = 0usize;
        // SAFETY: Neither message carries a pointer, and `answer` is writable.
        let sent = unsafe {
            SendMessageTimeoutW(
                search.window as *mut core::ffi::c_void,
                message,
                1,
                0,
                SMTO_BLOCK,
                10_000,
                &raw mut answer,
            )
        };
        assert_ne!(sent, 0, "message {message:#x} not answered");
        answer
    };
    assert_eq!(send(WM_QUERYENDSESSION), 1);
    send(WM_ENDSESSION);
    assert!(!wal.exists(), "answered before the index was closed");
    let deadline = Instant::now() + Duration::from_secs(5);
    while engine.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the engine keeps running");
        thread::sleep(Duration::from_millis(20));
    }
}

fn query_win32_file_id(path: &std::path::Path, is_dir: bool) -> u64 {
    let wide = to_wide_nul(&path.to_string_lossy());
    let flags = FILE_FLAG_OPEN_NO_RECALL
        | if is_dir {
            FILE_FLAG_BACKUP_SEMANTICS
        } else {
            0
        };
    // SAFETY: `wide` is NUL-terminated UTF-16; opens metadata-only handle without recalling cloud files.
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            flags,
            ptr::null_mut(),
        )
    };
    // SAFETY: `CreateFileW` returned a newly opened handle or `INVALID_HANDLE_VALUE`.
    let guard = unsafe { OwnedHandle::from_raw(raw) }.expect("open path for FileId query");
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `guard` is an open handle and `info` is stack-allocated.
    let ok = unsafe { GetFileInformationByHandle(guard.as_raw(), &raw mut info) };
    assert_ne!(ok, 0, "GetFileInformationByHandle failed for {path:?}");
    let frn = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    assert_ne!(frn, 0, "non-zero FileId expected for {path:?}");
    frn
}

#[test]
fn c3_probe_background_volume_crawler_frn_root_chain_deterministic() {
    let tmp = TempDir::new().expect("tempdir");
    let sub_dir = tmp.path().join("sub");
    fs::create_dir_all(&sub_dir).expect("create sub dir");
    let probe_file = sub_dir.join("crawler_det_probe.txt");
    fs::write(&probe_file, b"crawler deterministic payload").expect("write probe file");

    let db_utf8 = tmp
        .path()
        .join("crawler_det.db")
        .to_string_lossy()
        .into_owned();
    let pipeline = Arc::new(IndexPipeline::new());
    assert!(pipeline.open(&db_utf8, None));

    // Resolve the real drive letter, VolumeKey, root FRN, and ancestor chain of `sub_dir`.
    let sub_str = sub_dir.to_string_lossy().into_owned();
    let drive_char = sub_str
        .chars()
        .next()
        .expect("drive letter")
        .to_ascii_uppercase();
    let drive_u16 = drive_char as u16;
    let drive_prefix = format!("{drive_char}:");
    let drive_root = format!(r"{drive_char}:\");

    let vol_key = resolve_volume_key_for_drive_letter(drive_u16)
        .unwrap_or_else(|| VolumeKey::new([0xE1; 16], 0x2468_1357));
    let vol_id = pipeline.resolve_volume(&vol_key);
    assert!(pipeline.set_volume_available(vol_id, true, 1));
    pipeline.set_volume_rules(
        vol_id,
        VolumeSetting {
            key: drive_root.clone(),
            enabled: true,
            rules: Vec::new(),
        },
    );

    let root_frn = query_win32_file_id(std::path::Path::new(&drive_root), true);
    let mut records = vec![make_mft_v2(
        root_frn,
        root_frn,
        &drive_prefix,
        0,
        0,
        K_FILE_ATTRIBUTE_DIRECTORY,
    )];

    let mut parent_frn = root_frn;
    let mut cur_path = std::path::PathBuf::from(&drive_root);
    let tail = sub_str
        .strip_prefix(&drive_root)
        .expect("TempDir resides on drive root");
    for seg in tail.split('\\').filter(|s| !s.is_empty()) {
        cur_path.push(seg);
        let frn = query_win32_file_id(&cur_path, true);
        records.push(make_mft_v2(
            frn,
            parent_frn,
            seg,
            0,
            0,
            K_FILE_ATTRIBUTE_DIRECTORY,
        ));
        parent_frn = frn;
    }

    let file_frn = query_win32_file_id(&probe_file, false);
    records.push(make_mft_v2(
        file_frn,
        parent_frn,
        "crawler_det_probe.txt",
        27,
        4096,
        K_FILE_ATTRIBUTE_ARCHIVE,
    ));
    assert!(pipeline.apply_mft_batch_v2(vol_id, &records));

    let snap = pipeline.export_directory_snapshot_bounded(vol_id, &to_u16(&drive_prefix), 64);
    assert!(!snap.is_empty(), "snapshot must include root and ancestors");
    let storage_snap = pipeline.export_storage_snapshot(&to_u16(&drive_root));
    assert!(
        storage_snap.is_some(),
        "export_storage_snapshot must succeed with root FRN chain"
    );

    let search_resp = pipeline.search_indexed(
        &IndexedSearchRequest {
            request_id: 1,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 32,
            query: to_u16("crawler_det_probe.txt"),
            scope_path: Vec::new(),
        },
        None,
        None,
    );
    assert_eq!(search_resp.status, IndexedSearchStatus::Completed);
    assert_eq!(search_resp.candidates.len(), 1);
    assert_eq!(
        String::from_utf16_lossy(&search_resp.candidates[0].folder),
        sub_str
    );

    pipeline.close();
}

#[test]
fn c3_probe_background_volume_crawler_frn_root_chain_and_path_reconstruction() {
    let tmp = TempDir::new().expect("tempdir");
    let db_utf8 = tmp.path().join("crawler.db").to_string_lossy().into_owned();
    let pipeline = Arc::new(IndexPipeline::new());
    assert!(pipeline.open(&db_utf8, None));

    let conn = Arc::new(PrivilegedConnection::new());
    let vm = Arc::new(VolumeSessionManager::new(
        Arc::clone(&conn),
        Arc::clone(&pipeline),
    ));
    let crawler = Arc::new(BackgroundVolumeCrawler::new(
        Arc::clone(&pipeline),
        Arc::clone(&vm),
    ));
    crawler.start();

    let wait_until = Instant::now() + Duration::from_secs(4);
    let mut search_all = IndexedSearchResponse::default();
    while Instant::now() < wait_until {
        if pipeline.has_indexed_entries() {
            let resp = pipeline.search_indexed(
                &IndexedSearchRequest {
                    request_id: 1,
                    scope: 3,
                    sort_field: 0,
                    descending: false,
                    max_results: 32,
                    query: to_u16("*"),
                    scope_path: Vec::new(),
                },
                None,
                None,
            );
            if resp.status == IndexedSearchStatus::Completed && !resp.candidates.is_empty() {
                search_all = resp;
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    crawler.stop();
    assert!(
        pipeline.has_indexed_entries(),
        "crawler should index root/ancestor seed + initial batch within 4s"
    );

    let vols = pipeline.get_all_volumes();
    assert!(!vols.is_empty());
    let c_key = resolve_volume_key_for_drive_letter(b'C' as u16);
    let target_vol = c_key
        .and_then(|k| vols.iter().find(|v| v.key == k).map(|v| v.row_id))
        .unwrap_or(vols[0].row_id);

    let snap = pipeline.export_directory_snapshot_bounded(target_vol, &to_u16("C:"), 16);
    assert!(!snap.is_empty(), "snapshot export must succeed");
    let storage_snap = pipeline.export_storage_snapshot(&to_u16(r"C:\"));
    assert!(
        storage_snap.is_some(),
        "storage snapshot export must succeed"
    );
    assert_eq!(search_all.status, IndexedSearchStatus::Completed);
    assert!(
        !search_all.candidates.is_empty(),
        "search_indexed('*') must return reconstructed entries"
    );
    assert!(
        search_all
            .candidates
            .iter()
            .any(|c| !c.folder.is_empty() || !c.name.is_empty())
    );

    pipeline.close();
}

/// L1 + L2 regression:
/// 1. Non-reading stalled peer beside a healthy peer is explicitly disconnected on outbound
///    budget overflow without stalling or disrupting the healthy peer.
/// 2. Under sustained discrete traffic, replaceable state (`NewGeneration`, `EngineStatus`)
///    is fairly interleaved within the burst quota rather than starved.
/// 3. Writer and reader spawn failures roll back registrations and handles cleanly.
/// 4. Repeated reconnect cycles reap finished reader threads live before `UiServer::stop()`.
#[test]
fn l1_l2_stalled_peer_backpressure_fair_state_spawn_rollback_and_reader_reaping() {
    use ff_engine::ui_server::UiServerWorkerKind;
    use ff_protocol::ui_protocol::{NewGenerationPayload, PrivilegedPathStatus};

    let tmp = TempDir::new().expect("tempdir");
    let db_utf8 = tmp
        .path()
        .join("l1_l2_transport.db")
        .to_string_lossy()
        .into_owned();
    let pipeline = Arc::new(IndexPipeline::new());
    assert!(pipeline.open(&db_utf8, None));
    let key = VolumeKey::new([0x4C; 16], 0x1111_0001);
    let vol_id = pipeline.resolve_volume(&key);
    assert!(pipeline.set_volume_available(vol_id, true, 1));
    let mut seed_records = vec![
        make_mft_v2(5, 5, "C:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
        make_mft_v2(10, 5, "Folder", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
    ];
    for i in 0..250u64 {
        seed_records.push(make_mft_v2(
            11 + i,
            10,
            &format!("backpressure_payload_item_{i:04}_padding_filename_abcdef0123456789.txt"),
            128,
            4096,
            K_FILE_ATTRIBUTE_ARCHIVE,
        ));
    }
    assert!(pipeline.apply_mft_batch_v2(vol_id, &seed_records));

    let publisher = Arc::new(SnapshotPublisher::new());
    let snap_prefix = format!(r"Local\FastFiles.L1L2.{}.", unique_token("snap"));
    assert!(publisher.start(0, Some(&snap_prefix)));
    let watcher = Arc::new(DirectoryWatcher::new());
    let conn = Arc::new(PrivilegedConnection::new());
    let vm = Arc::new(VolumeSessionManager::new(conn, Arc::clone(&pipeline)));
    let crawler = Arc::new(BackgroundVolumeCrawler::new(
        Arc::clone(&pipeline),
        Arc::clone(&vm),
    ));

    let server = Arc::new(UiServer::new(
        Arc::clone(&pipeline),
        Arc::clone(&publisher),
        watcher,
        vm,
        crawler,
    ));
    server.set_peer_session_verification_for_testing(false);
    // Tight outbound limits: max 4 discrete frames, max 48 KiB total, 120 ms write timeout.
    server.set_outbound_limits_for_testing(4, 48 * 1024, Duration::from_millis(120));

    let pipe_name = format!(r"\\.\pipe\FastFiles.L1L2.{}", unique_token("pipe"));
    assert!(server.start(0, Some(&pipe_name)));
    server.publish_snapshot();

    // --- Part A: Spawn failure rollback (both Writer and Reader spawn failures) ---
    for fail_kind in [UiServerWorkerKind::Writer, UiServerWorkerKind::Reader] {
        server.set_spawn_fault_injector_for_testing(Some(Arc::new(move |k| k == fail_kind)));
        let probe_client = connect_pipe_client(&pipe_name);
        let _ = PipeFraming::write_frame_overlapped(
            &probe_client,
            UiMessageType::Subscribe.to_u16(),
            &[],
            None,
            Some(Instant::now() + Duration::from_millis(200)),
        );
        // Server must roll back half-created session and disconnect cleanly.
        assert!(read_ui_frame_timeout(&probe_client, Duration::from_millis(500)).is_none());
        drop(probe_client);
        let wait_zero = Instant::now() + Duration::from_secs(2);
        while server.active_client_count() != 0 && Instant::now() < wait_zero {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            server.active_client_count(),
            0,
            "spawn failure for {fail_kind:?} must roll back client registration"
        );
    }
    server.set_spawn_fault_injector_for_testing(None);

    // --- Part B: Stalled non-reading peer beside a healthy peer ---
    let stalled = connect_pipe_client(&pipe_name);
    let healthy = connect_pipe_client(&pipe_name);
    let dl = Instant::now() + Duration::from_secs(3);

    // Subscribe both; read SubscribeAck ONLY on healthy (leave stalled unread!).
    assert!(PipeFraming::write_frame_overlapped(
        &stalled,
        UiMessageType::Subscribe.to_u16(),
        &[],
        None,
        Some(dl),
    ));
    assert!(PipeFraming::write_frame_overlapped(
        &healthy,
        UiMessageType::Subscribe.to_u16(),
        &[],
        None,
        Some(dl),
    ));
    let ack =
        read_ui_frame_timeout(&healthy, Duration::from_secs(2)).expect("healthy SubscribeAck");
    assert_eq!(
        ack.header.message_type,
        UiMessageType::SubscribeAck.to_u16()
    );

    // Flood stalled client with non-superseded discrete FolderAggregate replies (64B each;
    // > 1,500 frames exceed the 64 KiB Windows pipe kernel buffer and trigger real backpressure
    // + outbound-budget overload / write-timeout retirement on `stalled`).
    for req_id in 1..=2500u64 {
        let agg = RequestFolderAggregatePayload {
            request_id: req_id,
            volume_row_id: vol_id.0,
            parent_frn_low: 10,
            parent_frn_high: 0,
        };
        if !PipeFraming::write_frame_overlapped(
            &stalled,
            UiMessageType::RequestFolderAggregate.to_u16(),
            &agg.to_le_bytes(),
            None,
            Some(Instant::now() + Duration::from_millis(50)),
        ) {
            break;
        }
        if server.active_client_count() <= 1 {
            break;
        }
    }

    // Stalled peer must be retired explicitly while healthy peer remains active and responsive!
    let wait_retire = Instant::now() + Duration::from_secs(3);
    while server.active_client_count() > 1 && Instant::now() < wait_retire {
        thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(
        server.active_client_count(),
        1,
        "overloaded stalled peer must be disconnected while healthy peer stays connected"
    );
    drop(stalled);

    // --- Part C: Sustained discrete traffic + fair replaceable state interleaving on healthy peer ---
    // Raise limits slightly so a 10-request burst fits cleanly on the healthy peer, then send
    // 10 discrete requests alongside pending EngineStatus + NewGeneration updates.
    server.set_outbound_limits_for_testing(32, 256 * 1024, Duration::from_secs(2));
    let healthy2 = connect_pipe_client(&pipe_name);
    assert!(PipeFraming::write_frame_overlapped(
        &healthy2,
        UiMessageType::Subscribe.to_u16(),
        &[],
        None,
        Some(Instant::now() + Duration::from_secs(2)),
    ));
    let ack2 =
        read_ui_frame_timeout(&healthy2, Duration::from_secs(2)).expect("healthy2 SubscribeAck");
    assert_eq!(
        ack2.header.message_type,
        UiMessageType::SubscribeAck.to_u16()
    );

    for req_id in 100..112u64 {
        let agg = RequestFolderAggregatePayload {
            request_id: req_id,
            volume_row_id: vol_id.0,
            parent_frn_low: 10,
            parent_frn_high: 0,
        };
        assert!(PipeFraming::write_frame_overlapped(
            &healthy2,
            UiMessageType::RequestFolderAggregate.to_u16(),
            &agg.to_le_bytes(),
            None,
            Some(Instant::now() + Duration::from_secs(2)),
        ));
    }
    server.broadcast_engine_status(PrivilegedPathStatus::Active);
    server.broadcast_new_generation(999);

    let mut received_req_ids = Vec::new();
    let mut saw_engine_status = false;
    let mut saw_new_gen = false;
    let mut state_index_in_stream = None;
    let mut idx = 0usize;
    let drain_deadline = Instant::now() + Duration::from_secs(3);
    while (received_req_ids.len() < 12 || !saw_engine_status || !saw_new_gen)
        && Instant::now() < drain_deadline
    {
        if let Some(frame) = read_ui_frame_timeout(&healthy2, Duration::from_millis(500)) {
            idx += 1;
            match UiMessageType::from_u16(frame.header.message_type) {
                Some(UiMessageType::FolderAggregateResultV2) => {
                    let dec = FolderAggregateResultV2Payload::decode(&frame.payload).unwrap();
                    received_req_ids.push(dec.request_id);
                }
                Some(UiMessageType::EngineStatus) => {
                    saw_engine_status = true;
                    state_index_in_stream.get_or_insert(idx);
                }
                Some(UiMessageType::NewGeneration) => {
                    let dec = NewGenerationPayload::decode(&frame.payload).unwrap();
                    if dec.generation_id == 999 {
                        saw_new_gen = true;
                        state_index_in_stream.get_or_insert(idx);
                    }
                }
                _ => {}
            }
        }
    }
    assert_eq!(
        received_req_ids,
        (100..112u64).collect::<Vec<_>>(),
        "discrete replies must arrive strictly in order"
    );
    assert!(saw_engine_status, "EngineStatus must be delivered");
    assert!(saw_new_gen, "NewGeneration must be delivered");
    drop(healthy);
    drop(healthy2);

    // --- Part D: Reconnect loop reaps finished reader threads live before stop() ---
    for _ in 0..10 {
        let c = connect_pipe_client(&pipe_name);
        assert!(PipeFraming::write_frame_overlapped(
            &c,
            UiMessageType::Subscribe.to_u16(),
            &[],
            None,
            Some(Instant::now() + Duration::from_secs(2)),
        ));
        let _ = read_ui_frame_timeout(&c, Duration::from_secs(2));
        drop(c);
        thread::sleep(Duration::from_millis(15));
    }
    let wait_reap = Instant::now() + Duration::from_secs(2);
    while server.retained_reader_thread_count_for_testing() > 0 && Instant::now() < wait_reap {
        thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(
        server.retained_reader_thread_count_for_testing(),
        0,
        "completed client reader handles must be reaped before UiServer::stop()"
    );

    server.stop();
    publisher.stop();
    pipeline.close();
}

#[test]
fn d3_release_during_registration_33_watch_eviction_and_degraded_to_indexed_races() {
    use std::sync::Barrier;

    use ff_engine::directory_watcher::K_MAX_WATCHED_ROOTS;
    use ff_engine::ui_server::UiServerDirectoryHookPoint;
    use ff_engine::volume_identity::resolve_volume_key_for_drive_letter;
    use ff_protocol::settings::VolumeSetting;
    use ff_protocol::snapshot_format::DirectoryEnumerationStatus;
    use ff_protocol::ui_protocol::{
        ReleaseDirectoryWatchesAckPayload, RequestDirectoryPayload, SubscribeAckPayload,
        serialize_release_directory_watches_request,
    };
    use ff_protocol::windows_path::windows_path_equal_u16;

    let tmp = TempDir::new().expect("tempdir");
    let db_utf8 = tmp
        .path()
        .join("d3_races.db")
        .to_string_lossy()
        .into_owned();
    let dir_a = tmp.path().join("race_a");
    let dir_b = tmp.path().join("race_b");
    let dir_trans = tmp.path().join("trans_dir");
    fs::create_dir_all(&dir_a).expect("dir_a");
    fs::create_dir_all(&dir_b).expect("dir_b");
    fs::create_dir_all(&dir_trans).expect("dir_trans");
    fs::write(dir_a.join("a.txt"), b"a").expect("a.txt");
    fs::write(dir_b.join("b.txt"), b"b").expect("b.txt");
    fs::write(dir_trans.join("disk_old.txt"), b"old").expect("disk_old.txt");

    let dir_a_u16 = to_u16(&dir_a.to_string_lossy());
    let dir_b_u16 = to_u16(&dir_b.to_string_lossy());
    let dir_trans_u16 = to_u16(&dir_trans.to_string_lossy());

    let pipeline = Arc::new(IndexPipeline::new());
    assert!(pipeline.open(&db_utf8, None));

    let sid = current_session_id();
    let tok = unique_token("d3_race");
    let pipe_name = format!(r"\\.\pipe\FastFiles.D3Race.{tok}");
    let snap_prefix = format!(r"Local\FastFiles.D3RaceSnap.{tok}");

    let publisher = Arc::new(SnapshotPublisher::new());
    assert!(publisher.start(sid, Some(&snap_prefix)));
    let watcher = Arc::new(DirectoryWatcher::new());
    let conn = Arc::new(PrivilegedConnection::new());
    let vm = Arc::new(VolumeSessionManager::new(
        Arc::clone(&conn),
        Arc::clone(&pipeline),
    ));
    let crawler = Arc::new(BackgroundVolumeCrawler::new(
        Arc::clone(&pipeline),
        Arc::clone(&vm),
    ));
    let server = Arc::new(UiServer::new(
        Arc::clone(&pipeline),
        Arc::clone(&publisher),
        Arc::clone(&watcher),
        Arc::clone(&vm),
        Arc::clone(&crawler),
    ));
    server.assume_index_current_for_testing();
    assert!(server.start(sid, Some(&pipe_name)));
    server.publish_snapshot();

    let client = connect_pipe_client(&pipe_name);
    let deadline = Instant::now() + Duration::from_secs(15);
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::Subscribe.to_u16(),
        &[],
        None,
        Some(deadline),
    ));
    let ack_frame = read_ui_frame_timeout(&client, Duration::from_secs(3)).expect("SubscribeAck");
    let ack = SubscribeAckPayload::decode(&ack_frame.payload).expect("decode SubscribeAck");
    let base_prefix = String::from_utf16_lossy(&ack.section_name);

    let read_latest_snap = || {
        let g = publisher.current_generation();
        let sec = format!("{base_prefix}.{g}");
        read_mapped_snapshot_section(&sec, g).expect("map snap")
    };

    // --- Part 1: Barrier between working-set insertion and watch registration + unaffected dir_b ---
    let reg_enter = Arc::new(Barrier::new(2));
    let reg_exit = Arc::new(Barrier::new(2));
    let reg_fired = Arc::new(AtomicBool::new(false));
    {
        let dir_a_match = dir_a_u16.clone();
        let enter_b = Arc::clone(&reg_enter);
        let exit_b = Arc::clone(&reg_exit);
        let fired = Arc::clone(&reg_fired);
        server.set_directory_hook_for_testing(Some(Arc::new(move |point, path| {
            if point == UiServerDirectoryHookPoint::AfterInsertBeforeWatchRegister
                && windows_path_equal_u16(path, &dir_a_match)
                && !fired.swap(true, Ordering::AcqRel)
            {
                enter_b.wait();
                exit_b.wait();
            }
        })));
    }

    // Request dir_a (pauses right after insertion, before watch registration) and dir_b.
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::RequestDirectory.to_u16(),
        &RequestDirectoryPayload {
            path: dir_a_u16.clone(),
        }
        .encode()
        .unwrap(),
        None,
        Some(deadline),
    ));
    reg_enter.wait();

    // Enqueue unrelated dir_b, then release ONLY dir_a while dir_a is mid-registration.
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::RequestDirectory.to_u16(),
        &RequestDirectoryPayload {
            path: dir_b_u16.clone(),
        }
        .encode()
        .unwrap(),
        None,
        Some(deadline),
    ));
    let rel_bytes =
        serialize_release_directory_watches_request(77, std::slice::from_ref(&dir_a_u16)).unwrap();
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::ReleaseDirectoryWatches.to_u16(),
        &rel_bytes,
        None,
        Some(deadline),
    ));

    let mut got_rel_ack = false;
    let ack_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < ack_deadline {
        if let Some(frame) = read_ui_frame_timeout(&client, Duration::from_millis(500))
            && frame.header.message_type == UiMessageType::ReleaseDirectoryWatchesAck.to_u16()
        {
            let dec = ReleaseDirectoryWatchesAckPayload::decode(&frame.payload).unwrap();
            if dec.request_id == 77 {
                got_rel_ack = true;
                break;
            }
        }
    }
    assert!(got_rel_ack, "must receive ReleaseDirectoryWatchesAck");

    // Let dir_a's worker continue into watch registration -> post-registration recheck MUST
    // unwind its handle without recreating ownership, while dir_b completes normally.
    reg_exit.wait();
    server.set_directory_hook_for_testing(None);

    let wait_b = Instant::now() + Duration::from_secs(5);
    let mut b_ready = false;
    while Instant::now() < wait_b {
        let snap = read_latest_snap();
        if snap
            .iter()
            .any(|(p, d)| windows_path_equal_u16(p, &dir_b_u16) && d.entries.len() == 1)
            && !server.is_path_watched_for_testing(&dir_a_u16)
        {
            b_ready = true;
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(
        b_ready,
        "unrelated dir_b must complete while dir_a unwinds its late registration"
    );
    assert!(
        server
            .current_watch_owner_token_for_testing(&dir_a_u16)
            .is_none(),
        "late registration must not recreate ownership for released dir_a"
    );
    assert!(!server.is_path_watched_for_testing(&dir_a_u16));
    assert!(server.is_path_watched_for_testing(&dir_b_u16));
    // Verify OS directory handle was actually closed: dir_a can be removed immediately.
    fs::remove_dir_all(&dir_a).expect("released dir_a must not hold an open watch handle");

    // --- Part 2: 33 distinct watches -> bounded <= 32, evicted path invalidated & re-requestable ---
    let mut watch_dirs = Vec::with_capacity(K_MAX_WATCHED_ROOTS + 1);
    for i in 0..=(K_MAX_WATCHED_ROOTS) {
        let d = tmp.path().join(format!("w_{i:02}"));
        fs::create_dir_all(&d).expect("create watch dir");
        fs::write(d.join(format!("f_{i:02}.txt")), b"1").expect("write marker");
        let u16_p = to_u16(&d.to_string_lossy());
        assert!(PipeFraming::write_frame_overlapped(
            &client,
            UiMessageType::RequestDirectory.to_u16(),
            &RequestDirectoryPayload {
                path: u16_p.clone(),
            }
            .encode()
            .unwrap(),
            None,
            Some(deadline),
        ));
        // Wait for each watch to install sequentially so LRU order is deterministic.
        let w_deadline = Instant::now() + Duration::from_secs(4);
        while !server.is_path_watched_for_testing(&u16_p) && Instant::now() < w_deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            server.is_path_watched_for_testing(&u16_p),
            "watch {i} must install"
        );
        watch_dirs.push((d, u16_p));
    }
    assert!(
        server.active_watch_count_for_testing() <= K_MAX_WATCHED_ROOTS,
        "active native watches must stay <= {K_MAX_WATCHED_ROOTS}"
    );
    // `dir_b` was watched before w_00..w_32, so `dir_b` and `w_00` must have been evicted.
    let (ref w00_path, ref w00_u16) = watch_dirs[0];
    assert!(
        !server.is_path_watched_for_testing(w00_u16),
        "oldest watch w_00 must be evicted after 33rd watch"
    );
    // The watcher reports evictions after it releases its table, so the working set follows.
    let evicted_by = Instant::now() + Duration::from_secs(4);
    while server
        .current_watch_owner_token_for_testing(w00_u16)
        .is_some()
        && Instant::now() < evicted_by
    {
        thread::sleep(Duration::from_millis(2));
    }
    assert!(
        server
            .current_watch_owner_token_for_testing(w00_u16)
            .is_none(),
        "evicted degraded entry must be invalidated so cache capacity cannot imply coverage"
    );
    let snap_after_evict = read_latest_snap();
    assert!(
        !snap_after_evict
            .iter()
            .any(|(p, _)| windows_path_equal_u16(p, w00_u16)),
        "evicted path must not remain published as a stale unmonitored Success listing"
    );
    // Mutate evicted w_00 on disk and re-request -> revalidates fresh rows and watch.
    fs::write(w00_path.join("after_evict.txt"), b"fresh").expect("write after_evict.txt");
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::RequestDirectory.to_u16(),
        &RequestDirectoryPayload {
            path: w00_u16.clone(),
        }
        .encode()
        .unwrap(),
        None,
        Some(deadline),
    ));
    let wait_reval = Instant::now() + Duration::from_secs(5);
    let mut revalidated = false;
    while Instant::now() < wait_reval {
        let snap = read_latest_snap();
        if let Some((_, d)) = snap
            .iter()
            .find(|(p, _)| windows_path_equal_u16(p, w00_u16))
            && d.status == DirectoryEnumerationStatus::Success
            && d.entries.len() == 2
        {
            revalidated = true;
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(
        revalidated,
        "re-requesting evicted path must revalidate fresh rows"
    );

    // --- Part 3: Degraded-to-indexed transition + stale watch callback barrier ---
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::RequestDirectory.to_u16(),
        &RequestDirectoryPayload {
            path: dir_trans_u16.clone(),
        }
        .encode()
        .unwrap(),
        None,
        Some(deadline),
    ));
    let wait_trans = Instant::now() + Duration::from_secs(5);
    let mut old_tok = None;
    while Instant::now() < wait_trans {
        if server.is_path_watched_for_testing(&dir_trans_u16) {
            old_tok = server.current_watch_owner_token_for_testing(&dir_trans_u16);
            if old_tok.is_some() {
                break;
            }
        }
        thread::sleep(Duration::from_millis(15));
    }
    let old_tok = old_tok.expect("dir_trans must have degraded owner token");

    let cb_enter = Arc::new(Barrier::new(2));
    let cb_exit = Arc::new(Barrier::new(2));
    {
        let trans_match = dir_trans_u16.clone();
        let enter_b = Arc::clone(&cb_enter);
        let exit_b = Arc::clone(&cb_exit);
        let fired = Arc::new(AtomicBool::new(false));
        server.set_directory_hook_for_testing(Some(Arc::new(move |point, path| {
            if point == UiServerDirectoryHookPoint::BeforeWatchCallbackApply
                && windows_path_equal_u16(path, &trans_match)
                && !fired.swap(true, Ordering::AcqRel)
            {
                enter_b.wait();
                exit_b.wait();
            }
        })));
    }

    let srv_cb = Arc::clone(&server);
    let trans_for_cb = dir_trans_u16.clone();
    let stale_cb_thread = thread::spawn(move || {
        srv_cb.simulate_watch_callback_for_testing(&trans_for_cb, old_tok, false);
    });
    cb_enter.wait();

    // While the old degraded callback is paused mid-flight with `disk_old.txt`, populate
    // the index for the real chain leading to `dir_trans` with `indexed_new.txt` and publish!
    let trans_str = dir_trans.to_string_lossy().into_owned();
    let drive_char = trans_str
        .chars()
        .next()
        .filter(|c| c.is_ascii_alphabetic())
        .unwrap_or('C')
        .to_ascii_uppercase();
    let vol_key = resolve_volume_key_for_drive_letter(drive_char as u16)
        .expect("resolve volume key for temp drive");
    let vol_id = pipeline.resolve_volume(&vol_key);
    assert!(pipeline.set_volume_available(vol_id, true, 1));
    pipeline.set_volume_rules(
        vol_id,
        VolumeSetting {
            key: format!("{drive_char}:\\"),
            enabled: true,
            rules: Vec::new(),
        },
    );

    const DIR_ATTR: u32 = 0x10;
    const FILE_ATTR: u32 = 0x20;
    let mut chain_records = vec![make_mft_v2(5, 5, &format!("{drive_char}:"), 0, 0, DIR_ATTR)];
    let mut parent_frn = 5u64;
    let mut next_frn = 5000u64;
    let tail = trans_str
        .get(2..)
        .unwrap_or("")
        .trim_start_matches(['\\', '/']);
    for seg in tail.split(['\\', '/']).filter(|s| !s.is_empty()) {
        let cur_frn = next_frn;
        next_frn += 1;
        chain_records.push(make_mft_v2(cur_frn, parent_frn, seg, 0, 0, DIR_ATTR));
        parent_frn = cur_frn;
    }
    chain_records.push(make_mft_v2(
        next_frn,
        parent_frn,
        "indexed_new.txt",
        99,
        4096,
        FILE_ATTR,
    ));
    assert!(pipeline.apply_mft_batch_v2(vol_id, &chain_records));
    server.publish_snapshot();

    // Promotion must retire the old native watch and rotate owner_token.
    assert!(
        !server.is_path_watched_for_testing(&dir_trans_u16),
        "degraded-to-indexed promotion must retire native watch"
    );
    assert_ne!(
        server.current_watch_owner_token_for_testing(&dir_trans_u16),
        Some(old_tok)
    );

    // Release the old callback -> it MUST be discarded and CANNOT overwrite `indexed_new.txt`.
    cb_exit.wait();
    stale_cb_thread.join().expect("stale callback thread join");
    server.set_directory_hook_for_testing(None);

    // After a quiet period, the snapshot MUST still show `indexed_new.txt`, never `disk_old.txt`.
    thread::sleep(Duration::from_millis(60));
    let snap_final = read_latest_snap();
    let trans_entry = snap_final
        .iter()
        .find(|(p, _)| windows_path_equal_u16(p, &dir_trans_u16))
        .map(|(_, d)| d)
        .expect("dir_trans present in final snapshot");
    let final_names: Vec<String> = trans_entry
        .entries
        .iter()
        .map(|e| String::from_utf16_lossy(&e.name))
        .collect();
    assert_eq!(
        final_names,
        vec!["indexed_new.txt"],
        "stale degraded callback must not replace newer indexed listing"
    );

    drop(client);
    server.stop();
    assert_eq!(
        server.active_watch_count_for_testing(),
        0,
        "all native watch handles must recover to 0 on stop"
    );
    publisher.stop();
    pipeline.close();
}

#[test]
fn g3_batched_nonblocking_aggregate_coalescing_cancel_writer_progress_cycles_and_oracle() {
    use std::sync::Barrier;

    use ff_protocol::records::{K_USN_FIELD_MASK_ALL, UsnDeltaFixedV2, UsnDeltaV2};
    use ff_protocol::ui_protocol::{
        CancelIndexedSearchPayload, FolderAggregateResultV2Payload, FolderAggregateStatus,
        RequestFolderAggregatePayload, SubscribeAckPayload,
    };

    let tmp = TempDir::new().expect("tempdir");
    let db_utf8 = tmp.path().join("g3_agg.db").to_string_lossy().into_owned();
    let pipeline = Arc::new(IndexPipeline::new());
    assert!(pipeline.open(&db_utf8, None));

    let vol_key = VolumeKey {
        volume_guid: [0x63u8; 16],
        serial_number: 0x6363_0001,
    };
    let vol_id = pipeline.resolve_volume(&vol_key);
    assert!(pipeline.set_volume_available(vol_id, true, 1));

    const DIR_ATTR: u32 = 0x10;
    const FILE_ATTR: u32 = 0x20;

    // Build a wide+deep tree under FRN 100:
    //   100 (TreeRoot)
    //     -> 20 mid dirs (200..219)
    //       -> 10 leaf dirs each (200 total leaf dirs, 1000..1199)
    //         -> 10 files each (2,000 files, size = 1024 + idx, alloc = 4096)
    // Plus a cycle subtree under FRN 50000: 50001 -> 50002 -> 50001!
    let mut records = vec![
        make_mft_v2(5, 5, "C:", 0, 0, DIR_ATTR),
        make_mft_v2(100, 5, "WideRoot", 0, 0, DIR_ATTR),
        make_mft_v2(50_000, 5, "CycleRoot", 0, 0, DIR_ATTR),
        make_mft_v2(50_001, 50_000, "CycleA", 0, 0, DIR_ATTR),
        make_mft_v2(50_002, 50_001, "CycleB", 0, 0, DIR_ATTR),
        make_mft_v2(50_003, 50_002, "cycle_file.txt", 500, 4096, FILE_ATTR),
    ];

    let mut expected_items = 0u64;
    let mut expected_logical = 0u64;
    let mut expected_alloc = 0u64;
    let mut next_file_frn = 10_000u64;

    for m in 0..20u64 {
        let mid_frn = 200 + m;
        records.push(make_mft_v2(
            mid_frn,
            100,
            &format!("Mid_{m:02}"),
            0,
            0,
            DIR_ATTR,
        ));
        expected_items += 1;
        for l in 0..10u64 {
            let leaf_frn = 1000 + m * 10 + l;
            records.push(make_mft_v2(
                leaf_frn,
                mid_frn,
                &format!("Leaf_{m:02}_{l:02}"),
                0,
                0,
                DIR_ATTR,
            ));
            expected_items += 1;
            for f in 0..10u64 {
                let sz = 1024 + f * 17;
                let alloc = 4096;
                records.push(make_mft_v2(
                    next_file_frn,
                    leaf_frn,
                    &format!("f_{next_file_frn}.bin"),
                    sz,
                    alloc,
                    FILE_ATTR,
                ));
                next_file_frn += 1;
                expected_items += 1;
                expected_logical += sz;
                expected_alloc += alloc;
            }
        }
    }
    assert!(pipeline.apply_mft_batch_v2(vol_id, &records));

    // Reparent CycleA (50_001) under CycleB (50_002) via USN to introduce a true 2-node cycle
    // inside `CycleRoot` (50_000 -> 50_001 -> 50_002 -> 50_001), while keeping a second entry under 50_000.
    let cycle_entry = make_mft_v2(50_004, 50_000, "CycleEntry", 0, 0, DIR_ATTR);
    assert!(pipeline.apply_mft_batch_v2(vol_id, &[cycle_entry]));
    let cycle_usn = vec![
        UsnDeltaV2 {
            fixed: UsnDeltaFixedV2 {
                usn: 10,
                file_reference_number: 50_001,
                parent_file_reference_number: 50_002,
                reason: 0x2000,
                timestamp: 10,
                creation_time: 10,
                last_modified_time: 10,
                last_access_time: 10,
                size_bytes: 0,
                file_attributes: DIR_ATTR,
                field_mask: K_USN_FIELD_MASK_ALL,
                file_name_length_chars: 6,
            },
            file_name: to_u16("CycleA"),
        },
        UsnDeltaV2 {
            fixed: UsnDeltaFixedV2 {
                usn: 11,
                file_reference_number: 50_002,
                parent_file_reference_number: 50_004,
                reason: 0x2000,
                timestamp: 11,
                creation_time: 10,
                last_modified_time: 11,
                last_access_time: 11,
                size_bytes: 0,
                file_attributes: DIR_ATTR,
                field_mask: K_USN_FIELD_MASK_ALL,
                file_name_length_chars: 6,
            },
            file_name: to_u16("CycleB"),
        },
    ];
    // Note: create a self-cycle on 50_001 <-> 50_002 reachable from 50_001 directly!
    assert!(pipeline.apply_usn_batch_v2(vol_id, &cycle_usn));
    // Now set 50_002 parent back to 50_001 so querying 50_001 walks 50_001 -> 50_002 -> 50_001.
    let close_cycle = vec![UsnDeltaV2 {
        fixed: UsnDeltaFixedV2 {
            usn: 12,
            file_reference_number: 50_002,
            parent_file_reference_number: 50_001,
            reason: 0x2000,
            timestamp: 12,
            creation_time: 10,
            last_modified_time: 12,
            last_access_time: 12,
            size_bytes: 0,
            file_attributes: DIR_ATTR,
            field_mask: K_USN_FIELD_MASK_ALL,
            file_name_length_chars: 6,
        },
        file_name: to_u16("CycleB"),
    }];
    assert!(pipeline.apply_usn_batch_v2(vol_id, &close_cycle));

    // 1) Hot vs Cold oracle parity + SQL batching & directory-only visited-set bounds!
    let (hot_agg, hot_stats) =
        pipeline.get_folder_aggregate_until(vol_id, FileId::from_ntfs(100), &|| false);
    let hot_agg = hot_agg.expect("hot aggregate");
    assert_eq!(hot_agg.item_count, expected_items);
    assert_eq!(hot_agg.total_size_bytes, expected_logical);
    assert_eq!(hot_agg.total_allocated_size_bytes, expected_alloc);
    assert_eq!(hot_agg.allocated_bytes_total_count, expected_items);
    // 221 directories batched at 64/query -> <= 10 SQL statements (vs 222 unbatched)!
    assert!(
        hot_stats.sql_statements <= 12,
        "expected batched SQL traversal <= 12 statements for 221 dirs, got {}",
        hot_stats.sql_statements
    );
    // Directory-only visited set must stay bounded by directory count (221), NOT 2,220 total entries!
    assert!(
        hot_stats.peak_visited_dirs <= 225,
        "expected directory-only visited set <= 225, got {}",
        hot_stats.peak_visited_dirs
    );

    // Cycle detection terminates cleanly and marks truncated_or_overflowed / !complete.
    let (cycle_agg, _) =
        pipeline.get_folder_aggregate_until(vol_id, FileId::from_ntfs(50_001), &|| false);
    let cycle_agg = cycle_agg.expect("cycle aggregate");
    assert!(cycle_agg.truncated_or_overflowed);
    assert!(!cycle_agg.complete);

    // Cold volume fallback produces identical totals and batched stats.
    pipeline.set_projection_memory_budget(1);
    assert!(pipeline.is_volume_evicted(vol_id));
    let (cold_agg, cold_stats) =
        pipeline.get_folder_aggregate_until(vol_id, FileId::from_ntfs(100), &|| false);
    let cold_agg = cold_agg.expect("cold aggregate");
    assert_eq!(cold_agg, hot_agg);
    assert_eq!(cold_stats.sql_statements, hot_stats.sql_statements);

    // 2) Pause traversal mid-walk on UiServer:
    //    - Coalesce 4 duplicate requests into 1 traversal
    //    - Same-connection cancel & control frame progress immediately without blocking
    //    - Independent writer batch commits immediately without blocking behind traversal
    let sid = current_session_id();
    let tok = unique_token("g3_srv");
    let pipe_name = format!(r"\\.\pipe\FastFiles.G3Srv.{tok}");
    let snap_prefix = format!(r"Local\FastFiles.G3Snap.{tok}");
    let publisher = Arc::new(SnapshotPublisher::new());
    assert!(publisher.start(sid, Some(&snap_prefix)));
    let watcher = Arc::new(DirectoryWatcher::new());
    let conn = Arc::new(PrivilegedConnection::new());
    let vm = Arc::new(VolumeSessionManager::new(
        Arc::clone(&conn),
        Arc::clone(&pipeline),
    ));
    let crawler = Arc::new(BackgroundVolumeCrawler::new(
        Arc::clone(&pipeline),
        Arc::clone(&vm),
    ));
    let server = Arc::new(UiServer::new(
        Arc::clone(&pipeline),
        Arc::clone(&publisher),
        Arc::clone(&watcher),
        Arc::clone(&vm),
        Arc::clone(&crawler),
    ));
    assert!(server.start(sid, Some(&pipe_name)));
    server.publish_snapshot();

    let c1 = connect_pipe_client(&pipe_name);
    let c2 = connect_pipe_client(&pipe_name);
    let deadline = Instant::now() + Duration::from_secs(10);
    for c in [&c1, &c2] {
        assert!(PipeFraming::write_frame_overlapped(
            c,
            UiMessageType::Subscribe.to_u16(),
            &[],
            None,
            Some(deadline),
        ));
        let ack_f = read_ui_frame_timeout(c, Duration::from_secs(3)).expect("SubscribeAck");
        let _ = SubscribeAckPayload::decode(&ack_f.payload).expect("decode SubscribeAck");
    }

    let pause_enter = Arc::new(Barrier::new(2));
    let pause_exit = Arc::new(Barrier::new(2));
    let paused_once = Arc::new(AtomicBool::new(false));
    {
        let enter_b = Arc::clone(&pause_enter);
        let exit_b = Arc::clone(&pause_exit);
        let once = Arc::clone(&paused_once);
        pipeline.set_aggregate_batch_hook_for_testing(Some(Arc::new(move |vid, frn, _batch| {
            if vid == vol_id && frn == FileId::from_ntfs(100) && !once.swap(true, Ordering::AcqRel)
            {
                enter_b.wait();
                exit_b.wait();
            }
        })));
    }

    // Request 1 starts traversal and pauses at the barrier.
    let send_agg = |c: &OwnedHandle, req_id: u64, v: i64, frn: u64| {
        let p = RequestFolderAggregatePayload {
            request_id: req_id,
            volume_row_id: v,
            parent_frn_low: frn,
            parent_frn_high: 0,
        };
        assert!(PipeFraming::write_frame_overlapped(
            c,
            UiMessageType::RequestFolderAggregate.to_u16(),
            &p.to_le_bytes(),
            None,
            Some(deadline),
        ));
    };
    send_agg(&c1, 1001, vol_id.0, 100);
    pause_enter.wait();

    // While traversal 1001 is PAUSED:
    // (a) Enqueue 3 more requests for the SAME folder (1002 on c1, 2001 & 2002 on c2) -> coalesced!
    send_agg(&c1, 1002, vol_id.0, 100);
    send_agg(&c2, 2001, vol_id.0, 100);
    send_agg(&c2, 2002, vol_id.0, 100);

    // (b) Same connection c1 sends CancelIndexedSearch + an instant probe (vol_id=0) ->
    //     MUST return immediately while the slow traversal is still paused!
    let t_same_conn = Instant::now();
    assert!(PipeFraming::write_frame_overlapped(
        &c1,
        UiMessageType::CancelIndexedSearch.to_u16(),
        &CancelIndexedSearchPayload { request_id: 55 }.to_le_bytes(),
        None,
        Some(deadline),
    ));
    send_agg(&c1, 9001, 0, 0);
    let mut got_fast_probe = false;
    let probe_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < probe_deadline {
        if let Some(f) = read_ui_frame_timeout(&c1, Duration::from_millis(500))
            && f.header.message_type == UiMessageType::FolderAggregateResultV2.to_u16()
        {
            let dec = FolderAggregateResultV2Payload::decode(&f.payload).unwrap();
            if dec.request_id == 9001 {
                assert_eq!(dec.status, FolderAggregateStatus::NotFound);
                got_fast_probe = true;
                break;
            }
        }
    }
    assert!(
        got_fast_probe,
        "same-connection dispatch must progress while aggregate traversal is paused"
    );
    assert!(
        t_same_conn.elapsed() < Duration::from_millis(500),
        "same-connection dispatch took too long: {:?}",
        t_same_conn.elapsed()
    );

    // Requests join a traversal of the revision they arrive at, so all must be admitted before the
    // writer below moves it.
    let admitted_by = Instant::now() + Duration::from_secs(5);
    while server.aggregate_coordinator_stats_for_testing().1 < 3 {
        assert!(Instant::now() < admitted_by, "requests were not coalesced");
        thread::sleep(Duration::from_millis(1));
    }

    // (c) Independent writer commits a batch while traversal is paused -> MUST NOT block!
    let t_writer = Instant::now();
    let writer_rec = make_mft_v2(99_999, 5, "concurrent_writer.txt", 777, 4096, FILE_ATTR);
    assert!(pipeline.apply_mft_batch_v2(vol_id, &[writer_rec]));
    assert!(
        t_writer.elapsed() < Duration::from_millis(500),
        "independent writer blocked during paused aggregate traversal: {:?}",
        t_writer.elapsed()
    );

    // Release paused traversal -> all 4 coalesced waiters receive identical exact totals
    // from a SINGLE traversal!
    pause_exit.wait();
    pipeline.set_aggregate_batch_hook_for_testing(None);

    let read_expected_agg = |c: &OwnedHandle, expected_ids: &[u64]| {
        let mut seen = Vec::new();
        let d = Instant::now() + Duration::from_secs(5);
        while seen.len() < expected_ids.len() && Instant::now() < d {
            if let Some(f) = read_ui_frame_timeout(c, Duration::from_millis(500))
                && f.header.message_type == UiMessageType::FolderAggregateResultV2.to_u16()
            {
                let dec = FolderAggregateResultV2Payload::decode(&f.payload).unwrap();
                if expected_ids.contains(&dec.request_id) {
                    assert_eq!(dec.item_count, expected_items);
                    assert_eq!(dec.total_size_bytes, expected_logical);
                    assert_eq!(dec.total_allocated_size_bytes, expected_alloc);
                    assert_eq!(dec.status, FolderAggregateStatus::Resolved);
                    seen.push(dec.request_id);
                }
            }
        }
        seen.sort();
        assert_eq!(seen, expected_ids);
    };
    read_expected_agg(&c1, &[1001, 1002]);
    read_expected_agg(&c2, &[2001, 2002]);

    let (completed_traversals, coalesced_requests) =
        server.aggregate_coordinator_stats_for_testing();
    assert_eq!(
        completed_traversals, 1,
        "4 concurrent requests for the same folder must coalesce into 1 traversal"
    );
    assert_eq!(coalesced_requests, 3);

    // 3) Disconnect mid-traversal cancels the walk and releases the WAL read session cleanly!
    let disc_enter = Arc::new(Barrier::new(2));
    let disc_exit = Arc::new(Barrier::new(2));
    let disc_once = Arc::new(AtomicBool::new(false));
    {
        let enter_b = Arc::clone(&disc_enter);
        let exit_b = Arc::clone(&disc_exit);
        let once = Arc::clone(&disc_once);
        pipeline.set_aggregate_batch_hook_for_testing(Some(Arc::new(move |vid, frn, _batch| {
            if vid == vol_id && frn == FileId::from_ntfs(100) && !once.swap(true, Ordering::AcqRel)
            {
                enter_b.wait();
                exit_b.wait();
            }
        })));
    }
    send_agg(&c1, 3001, vol_id.0, 100);
    disc_enter.wait();
    drop(c1);
    let wait_retire = Instant::now() + Duration::from_secs(3);
    while server.active_client_count() > 1 && Instant::now() < wait_retire {
        thread::sleep(Duration::from_millis(10));
    }
    disc_exit.wait();
    pipeline.set_aggregate_batch_hook_for_testing(None);

    let wait_readers = Instant::now() + Duration::from_secs(3);
    while pipeline.get_read_plane_diagnostics().active_durable_readers > 0
        && Instant::now() < wait_readers
    {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        pipeline.get_read_plane_diagnostics().active_durable_readers,
        0,
        "cancelled aggregate traversal must release WAL read session promptly"
    );

    drop(c2);
    server.stop();
    publisher.stop();
    pipeline.close();
}

#[test]
fn p1_p2_p3_repeated_requests_five_volume_budget_racing_exports_and_oversized_demand() {
    use std::sync::Barrier;

    use ff_engine::ui_server::UiServerPublishHookPoint;
    use ff_protocol::records::{K_USN_FIELD_MASK_ALL, UsnDeltaFixedV2, UsnDeltaV2};
    use ff_protocol::settings::VolumeSetting;
    use ff_protocol::snapshot_format::{
        DirectoryEnumerationStatus, PooledSnapshotDirectoryBuilder,
        serialized_pooled_directory_bytes, serialized_pooled_slice_size,
    };
    use ff_protocol::ui_protocol::{
        DirectoryErrorPayload, DirectoryErrorReason, RequestDirectoryPayload, SubscribeAckPayload,
    };
    use ff_protocol::windows_path::windows_path_equal_u16;

    // 0) Real-format sizing check: `serialized_pooled_directory_bytes` matches exact slice size.
    {
        let mut b = PooledSnapshotDirectoryBuilder::new();
        b.set_status(DirectoryEnumerationStatus::Success);
        let _ = b.add_entry(
            &to_u16("check.bin"),
            false,
            100,
            4096,
            true,
            0x20,
            1,
            2,
            1,
            10,
            0,
            5,
            0,
        );
        let pooled = b.build();
        let path = to_u16(r"V:\SizingCheck");
        let entry_bytes = serialized_pooled_directory_bytes(&path, &pooled).unwrap();
        let full_bytes = serialized_pooled_slice_size(&[(path.as_slice(), &pooled)]);
        assert_eq!(entry_bytes + 4, full_bytes);
    }

    let tmp = TempDir::new().expect("tempdir");
    let db_utf8 = tmp
        .path()
        .join("p1_p2_p3.db")
        .to_string_lossy()
        .into_owned();
    let pipeline = Arc::new(IndexPipeline::new());
    assert!(pipeline.open(&db_utf8, None));

    const DIR_ATTR: u32 = 0x10;
    const FILE_ATTR: u32 = 0x20;

    // Populate FIVE active volumes (V:, W:, X:, Y:, Z:), each with 160 shallow directories
    // (800 total directories > 512 global warmup budget) + a deep requested directory on V:.
    let drive_letters = ['V', 'W', 'X', 'Y', 'Z'];
    let mut vol_ids = Vec::new();
    for (idx, &drive) in drive_letters.iter().enumerate() {
        let key = VolumeKey {
            volume_guid: [0xA0 + idx as u8; 16],
            serial_number: 0x5000 + idx as u32,
        };
        let vid = pipeline.resolve_volume(&key);
        assert!(pipeline.set_volume_available(vid, true, 1));
        pipeline.set_volume_rules(
            vid,
            VolumeSetting {
                key: format!("{drive}:\\"),
                enabled: true,
                rules: Vec::new(),
            },
        );
        let mut recs = vec![make_mft_v2(5, 5, &format!("{drive}:"), 0, 0, DIR_ATTR)];
        for d in 0..160u64 {
            let d_frn = 100 + d;
            recs.push(make_mft_v2(
                d_frn,
                5,
                &format!("Dir_{d:03}"),
                0,
                0,
                DIR_ATTR,
            ));
            recs.push(make_mft_v2(
                1000 + d,
                d_frn,
                &format!("file_{d:03}.txt"),
                512,
                4096,
                FILE_ATTR,
            ));
        }
        if drive == 'V' {
            recs.push(make_mft_v2(9001, 100, "DeepA", 0, 0, DIR_ATTR));
            recs.push(make_mft_v2(9002, 9001, "DeepB", 0, 0, DIR_ATTR));
            recs.push(make_mft_v2(9003, 9002, "v1_file.txt", 42, 4096, FILE_ATTR));
        }
        assert!(pipeline.apply_mft_batch_v2(vid, &recs));
        vol_ids.push(vid);
    }

    let sid = current_session_id();
    let tok = unique_token("p123");
    let pipe_name = format!(r"\\.\pipe\FastFiles.P123.{tok}");
    let snap_prefix = format!(r"Local\FastFiles.P123Snap.{tok}");

    let publisher = Arc::new(SnapshotPublisher::new());
    assert!(publisher.start(sid, Some(&snap_prefix)));
    let watcher = Arc::new(DirectoryWatcher::new());
    let conn = Arc::new(PrivilegedConnection::new());
    let vm = Arc::new(VolumeSessionManager::new(
        Arc::clone(&conn),
        Arc::clone(&pipeline),
    ));
    let crawler = Arc::new(BackgroundVolumeCrawler::new(
        Arc::clone(&pipeline),
        Arc::clone(&vm),
    ));
    let server = Arc::new(UiServer::new(
        Arc::clone(&pipeline),
        Arc::clone(&publisher),
        Arc::clone(&watcher),
        Arc::clone(&vm),
        Arc::clone(&crawler),
    ));
    server.assume_index_current_for_testing();
    assert!(server.start(sid, Some(&pipe_name)));
    server.publish_snapshot();

    // P3: 5 populated volumes MUST share the global 512 warmup allowance (never 5 * 128 = 640!).
    let stats_5vol = server.publish_stats_for_testing();
    assert!(
        stats_5vol.last_warmup_dirs <= 512,
        "combined warmup across 5 volumes must be <= 512, got {}",
        stats_5vol.last_warmup_dirs
    );
    assert!(
        stats_5vol.last_warmup_dirs >= 500,
        "expected warmup to utilize budget across 5 volumes, got {}",
        stats_5vol.last_warmup_dirs
    );

    let client = connect_pipe_client(&pipe_name);
    let deadline = Instant::now() + Duration::from_secs(15);
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::Subscribe.to_u16(),
        &[],
        None,
        Some(deadline),
    ));
    let ack_f = read_ui_frame_timeout(&client, Duration::from_secs(3)).expect("SubscribeAck");
    let ack = SubscribeAckPayload::decode(&ack_f.payload).expect("decode SubscribeAck");
    let base_prefix = String::from_utf16_lossy(&ack.section_name);

    // P1: Warm up one deep directory request, then repeat 100 identical requests ->
    // ZERO redundant full serializations and ZERO redundant volume exports!
    let deep_v = to_u16(r"V:\Dir_000\DeepA\DeepB");
    let send_req_dir = |p: &Vec<u16>| {
        assert!(PipeFraming::write_frame_overlapped(
            &client,
            UiMessageType::RequestDirectory.to_u16(),
            &RequestDirectoryPayload { path: p.clone() }
                .encode()
                .unwrap(),
            None,
            Some(deadline),
        ));
    };
    send_req_dir(&deep_v);
    let wait_warm = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait_warm {
        let g = publisher.current_generation();
        if let Some(snap) = read_mapped_snapshot_section(&format!("{base_prefix}.{g}"), g)
            && snap.iter().any(|(p, _)| windows_path_equal_u16(p, &deep_v))
        {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }

    let stats_before_100 = server.publish_stats_for_testing();
    let gen_before_100 = publisher.current_generation();
    for _ in 0..100 {
        send_req_dir(&deep_v);
    }
    thread::sleep(Duration::from_millis(150));
    let stats_after_100 = server.publish_stats_for_testing();
    assert_eq!(
        publisher.current_generation(),
        gen_before_100,
        "100 repeated unchanged requests must produce ZERO redundant generations"
    );
    assert_eq!(
        stats_after_100.committed_generations, stats_before_100.committed_generations,
        "100 repeated unchanged requests must produce ZERO redundant full serializations"
    );
    assert_eq!(
        stats_after_100.volume_export_calls, stats_before_100.volume_export_calls,
        "100 repeated unchanged requests must produce ZERO redundant volume exports"
    );

    // P2: Delay an older build before commit while a newer USN revision arrives ->
    // no later generation may regress and the final generation must deliver the newer name!
    let race_enter = Arc::new(Barrier::new(2));
    let race_exit = Arc::new(Barrier::new(2));
    let hooked = Arc::new(AtomicBool::new(false));
    {
        let enter_b = Arc::clone(&race_enter);
        let exit_b = Arc::clone(&race_exit);
        let fired = Arc::clone(&hooked);
        server.set_publish_hook_for_testing(Some(Arc::new(move |pt, _| {
            if pt == UiServerPublishHookPoint::AfterExportBeforeCommit
                && !fired.swap(true, Ordering::AcqRel)
            {
                enter_b.wait();
                exit_b.wait();
            }
        })));
    }

    // Commit v2_older.txt and start publish on thread 1 (pauses right before commit).
    let make_rename = |usn: u64, name: &str| UsnDeltaV2 {
        fixed: UsnDeltaFixedV2 {
            usn,
            file_reference_number: 9003,
            parent_file_reference_number: 9002,
            reason: 0x2000,
            timestamp: usn,
            creation_time: 1,
            last_modified_time: usn,
            last_access_time: usn,
            size_bytes: 42,
            file_attributes: FILE_ATTR,
            field_mask: K_USN_FIELD_MASK_ALL,
            file_name_length_chars: name.len() as u16,
        },
        file_name: to_u16(name),
    };
    assert!(pipeline.apply_usn_batch_v2(vol_ids[0], &[make_rename(10, "v2_older.txt")]));
    let srv_pub1 = Arc::clone(&server);
    let pub_t1 = thread::spawn(move || srv_pub1.publish_snapshot());
    race_enter.wait();

    // While build 1 (v2_older.txt) is paused before commit, commit v3_newest.txt and
    // invoke publish_snapshot concurrently from a second thread (coalesced onto pending_rerun!).
    assert!(pipeline.apply_usn_batch_v2(vol_ids[0], &[make_rename(11, "v3_newest.txt")]));
    let srv_pub2 = Arc::clone(&server);
    let pub_t2 = thread::spawn(move || srv_pub2.publish_snapshot());
    thread::sleep(Duration::from_millis(20));

    race_exit.wait();
    pub_t1.join().expect("pub_t1 join");
    pub_t2.join().expect("pub_t2 join");
    server.set_publish_hook_for_testing(None);

    let g_final = publisher.current_generation();
    let snap_final =
        read_mapped_snapshot_section(&format!("{base_prefix}.{g_final}"), g_final).expect("snap");
    let deep_dir = snap_final
        .iter()
        .find(|(p, _)| windows_path_equal_u16(p, &deep_v))
        .map(|(_, d)| d)
        .expect("deep_v present");
    let final_names: Vec<String> = deep_dir
        .entries
        .iter()
        .map(|e| String::from_utf16_lossy(&e.name))
        .collect();
    assert_eq!(
        final_names,
        vec!["v3_newest.txt"],
        "delayed older export must never overwrite or regress newer revision"
    );

    // P3: Tight byte budget -> single oversized demand fails explicitly with PublishFailed,
    // while a subsequent smaller directory request STILL succeeds!
    let oversized_dir = tmp.path().join("oversized_p3");
    let small_dir = tmp.path().join("small_p3");
    fs::create_dir_all(&oversized_dir).expect("oversized_dir");
    fs::create_dir_all(&small_dir).expect("small_dir");
    for i in 0..40 {
        fs::write(
            oversized_dir.join(format!("oversized_entry_{i:02}.txt")),
            b"x",
        )
        .expect("write oversized");
    }
    fs::write(small_dir.join("ok.txt"), b"y").expect("write small");

    server.set_publish_budgets_for_testing(64, 1024);
    publisher.set_limits_for_testing(1024, 4096);

    let oversized_u16 = to_u16(&oversized_dir.to_string_lossy());
    let small_u16 = to_u16(&small_dir.to_string_lossy());
    send_req_dir(&oversized_u16);

    let mut got_publish_failed = false;
    let err_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < err_deadline {
        if let Some(f) = read_ui_frame_timeout(&client, Duration::from_millis(500))
            && f.header.message_type == UiMessageType::DirectoryError.to_u16()
        {
            let err = DirectoryErrorPayload::decode(&f.payload).unwrap();
            if err.reason == DirectoryErrorReason::PublishFailed
                && windows_path_equal_u16(&err.path, &oversized_u16)
            {
                got_publish_failed = true;
                break;
            }
        }
    }
    assert!(
        got_publish_failed,
        "single oversized demand must surface DirectoryError(PublishFailed)"
    );
    assert!(
        server
            .publish_stats_for_testing()
            .oversized_demand_rejections
            >= 1
    );

    // Subsequent smaller request MUST still succeed and publish cleanly within the 1024 B budget!
    send_req_dir(&small_u16);
    let mut small_published = false;
    let small_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < small_deadline {
        let g = publisher.current_generation();
        if let Some(snap) = read_mapped_snapshot_section(&format!("{base_prefix}.{g}"), g)
            && let Some((_, d)) = snap
                .iter()
                .find(|(p, _)| windows_path_equal_u16(p, &small_u16))
            && d.status == DirectoryEnumerationStatus::Success
            && d.entries.len() == 1
        {
            small_published = true;
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(
        small_published,
        "smaller demand after oversized rejection must still succeed"
    );
    assert!(
        server.publish_stats_for_testing().last_encoded_bytes <= 1024,
        "encoded payload must respect the 1024-byte ceiling"
    );
    assert!(
        publisher.retained_mapping_count() <= 2,
        "tight retained-bytes budget must trim older retained mappings (keeping current + 1 prior)"
    );

    drop(client);
    server.stop();
    publisher.stop();
    pipeline.close();
}

#[test]
fn q1_q3_dual_pane_overlapping_search_supersession_and_501_hidden_size_ordering() {
    const K_FILE_ATTRIBUTE_HIDDEN: u32 = 0x0000_0002;

    let tmp = TempDir::new().expect("tempdir");
    let db_utf8 = tmp
        .path()
        .join("q1_q3_search.db")
        .to_string_lossy()
        .into_owned();
    let pipeline = Arc::new(IndexPipeline::new());
    assert!(pipeline.open(&db_utf8, None));

    let vol_id = pipeline.resolve_volume(&VolumeKey::new([0xD5; 16], 0x5151_5353));
    pipeline.set_volume_rules(
        vol_id,
        VolumeSetting {
            key: r"Z:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );

    // Populate Z:\PaneA with:
    // - 100 huge hidden files (`size = 10_000_000 + i`, FILE_ATTRIBUTE_HIDDEN)
    // - 520 visible files (`size = (i + 1) * 100`, so index 519 ranks 520th in default name order
    //   and is the LARGEST visible file at 52_000 bytes!).
    // Populate Z:\PaneB with 5 distinct files.
    let mut batch = vec![
        make_mft_v2(5, 5, "Z:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
        make_mft_v2(10, 5, "PaneA", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
        make_mft_v2(20, 5, "PaneB", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
    ];
    for i in 0..100u64 {
        batch.push(make_mft_v2(
            1000 + i,
            10,
            &format!("report_a_{i:04}.dat"),
            10_000_000 + i,
            10_000_000 + i,
            K_FILE_ATTRIBUTE_ARCHIVE | K_FILE_ATTRIBUTE_HIDDEN,
        ));
    }
    for i in 0..520u64 {
        batch.push(make_mft_v2(
            2000 + i,
            10,
            &format!("report_v_{i:04}.dat"),
            (i + 1) * 100,
            (i + 1) * 100,
            K_FILE_ATTRIBUTE_ARCHIVE,
        ));
    }
    for i in 0..5u64 {
        batch.push(make_mft_v2(
            5000 + i,
            20,
            &format!("beta_doc_{i:02}.txt"),
            500 + i,
            4096,
            K_FILE_ATTRIBUTE_ARCHIVE,
        ));
    }
    assert!(pipeline.apply_mft_batch_v2(vol_id, &batch));
    assert!(pipeline.mark_scan_complete(vol_id));

    // Verify Q3 on BOTH live read-plane (before compact build) AND compact search index!
    for pass in 0..2 {
        if pass == 1 {
            assert!(pipeline.rebuild_compact_index(None));
        }
        let req = IndexedSearchRequest {
            request_id: (1u64 << 56) | (10 + pass),
            scope: 1,      // CurrentSubtree
            sort_field: 3, // Size
            descending: true,
            max_results: 500,
            query: to_u16("report -is:hidden"),
            scope_path: to_u16(r"Z:\PaneA"),
        };
        let resp = pipeline.search_indexed(&req, None, None);
        assert_eq!(resp.status, IndexedSearchStatus::Completed, "pass {pass}");
        assert!(
            resp.truncated,
            "520 visible matches > 500 cap (pass {pass})"
        );
        assert_eq!(resp.candidates.len(), 500, "pass {pass}");
        // Largest visible file (`report_v_0519.dat`, id=2519, size=52000) MUST rank #1!
        assert_eq!(resp.candidates[0].id, 2519, "pass {pass}");
        assert_eq!(resp.candidates[0].size_bytes, 52_000, "pass {pass}");
        // 500th returned visible file must be `report_v_0020.dat` (id=2020, size=2100).
        assert_eq!(resp.candidates[499].id, 2020, "pass {pass}");
        assert_eq!(resp.candidates[499].size_bytes, 2_100, "pass {pass}");
        // Zero hidden entries (ids 1000..1100) may occupy any slot!
        assert!(
            resp.candidates
                .iter()
                .all(|c| !(1000..1100).contains(&c.id)),
            "hidden entries must be excluded before cap (pass {pass})"
        );
    }

    // Verify Q1 over live UiServer pipe: two overlapping pane-tagged searches on the SAME
    // connection for Z:\PaneA and Z:\PaneB BOTH complete with their exact scopes!
    let harness = UiHarness::start("q1_dual_pane", Arc::clone(&pipeline));
    let client = connect_pipe_client(&harness.pipe_name);
    let deadline = Instant::now() + Duration::from_secs(6);
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::Subscribe.to_u16(),
        &[],
        None,
        Some(deadline),
    ));
    let _ = read_ui_frame_timeout(&client, Duration::from_secs(2)).expect("SubscribeAck");

    let pane0_req_id = (1u64 << 56) | 1;
    let pane1_req_id = (2u64 << 56) | 2;
    let req_p0 = IndexedSearchRequest {
        request_id: pane0_req_id,
        scope: 1,
        sort_field: 3,
        descending: true,
        max_results: 500,
        query: to_u16("report -is:hidden"),
        scope_path: to_u16(r"Z:\PaneA"),
    };
    let req_p1 = IndexedSearchRequest {
        request_id: pane1_req_id,
        scope: 1,
        sort_field: 1,
        descending: false,
        max_results: 500,
        query: to_u16("beta_doc"),
        scope_path: to_u16(r"Z:\PaneB"),
    };
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::RequestIndexedSearch.to_u16(),
        &serialize_indexed_search_request(&req_p0).unwrap(),
        None,
        Some(deadline),
    ));
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::RequestIndexedSearch.to_u16(),
        &serialize_indexed_search_request(&req_p1).unwrap(),
        None,
        Some(deadline),
    ));

    let mut got_p0: Option<IndexedSearchResponse> = None;
    let mut got_p1: Option<IndexedSearchResponse> = None;
    let wait_end = Instant::now() + Duration::from_secs(5);
    while (got_p0.is_none() || got_p1.is_none()) && Instant::now() < wait_end {
        if let Some(msg) = read_ui_frame_timeout(&client, Duration::from_secs(2))
            && msg.header.message_type == UiMessageType::IndexedSearchResultV2.to_u16()
        {
            let r = parse_indexed_search_response_v2(&msg.payload).unwrap();
            if r.request_id == pane0_req_id {
                got_p0 = Some(r);
            } else if r.request_id == pane1_req_id {
                got_p1 = Some(r);
            }
        }
    }
    let r0 = got_p0.expect("pane 0 search completed");
    let r1 = got_p1.expect("pane 1 search completed");
    assert_eq!(r0.status, IndexedSearchStatus::Completed);
    assert_eq!(r0.candidates.len(), 500);
    assert_eq!(r0.candidates[0].id, 2519);
    assert_eq!(r1.status, IndexedSearchStatus::Completed);
    assert_eq!(r1.candidates.len(), 5);
    assert!(r1.candidates.iter().all(|c| (5000..5005).contains(&c.id)));
}

fn z_current_process_handle_count() -> u32 {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut core::ffi::c_void;
        fn GetProcessHandleCount(h_process: *mut core::ffi::c_void, p_count: *mut u32) -> i32;
    }
    let mut count = 0u32;
    // SAFETY: Querying process handle count for current process.
    unsafe {
        let _ = GetProcessHandleCount(GetCurrentProcess(), &raw mut count);
    }
    count
}

struct ZReleaseGuard(Arc<(parking_lot::Mutex<bool>, parking_lot::Condvar)>);
impl Drop for ZReleaseGuard {
    fn drop(&mut self) {
        *self.0.0.lock() = true;
        self.0.1.notify_all();
    }
}

/// Z1 & Z2:
/// - Z1: Late watch registration resuming AFTER `UiServer::stop()` begins MUST NOT leave
///   a surviving watch or retain `UiServer` via its callback.
/// - Z2: Complete engine graph with producer callbacks wired starts and stops repeatedly
///   in-process; dropping external `Arc`s releases EVERY owner (`Weak::upgrade().is_none()`)
///   and native handle counts return to baseline.
#[test]
fn z1_z2_late_watch_during_stop_and_repeated_graph_teardown_release_owners_and_handles() {
    use ff_engine::ui_server::UiServerDirectoryHookPoint;
    use ff_protocol::windows_path::windows_path_equal_u16;

    // --- Part A (Z1): Pause directory worker at AfterInsertBeforeWatchRegister, start stop(), resume ---
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("z1_stop.db");
    let dir_z1 = tmp.path().join("z1_dir");
    fs::create_dir_all(&dir_z1).expect("dir_z1");
    fs::write(dir_z1.join("file.txt"), b"hello").expect("file.txt");
    let dir_z1_u16 = to_u16(&dir_z1.to_string_lossy());

    let sid = current_session_id();
    let tok = unique_token("z1_stop");
    let pipe_name = format!(r"\\.\pipe\FastFiles.Z1.{tok}");
    let snap_prefix = format!(r"Local\FastFiles.Z1Snap.{tok}");

    let pipeline = Arc::new(IndexPipeline::new());
    assert!(pipeline.open(&db_path.to_string_lossy(), None));
    let publisher = Arc::new(SnapshotPublisher::new());
    assert!(publisher.start(sid, Some(&snap_prefix)));
    let watcher = Arc::new(DirectoryWatcher::new());
    let conn = Arc::new(PrivilegedConnection::new());
    let vm = Arc::new(VolumeSessionManager::new(
        Arc::clone(&conn),
        Arc::clone(&pipeline),
    ));
    let crawler = Arc::new(BackgroundVolumeCrawler::new(
        Arc::clone(&pipeline),
        Arc::clone(&vm),
    ));
    let server = Arc::new(UiServer::new(
        Arc::clone(&pipeline),
        Arc::clone(&publisher),
        Arc::clone(&watcher),
        Arc::clone(&vm),
        Arc::clone(&crawler),
    ));

    let entered = Arc::new((parking_lot::Mutex::new(false), parking_lot::Condvar::new()));
    let release = Arc::new((parking_lot::Mutex::new(false), parking_lot::Condvar::new()));
    // Declare RAII guard AFTER `server` so unwind releases the worker before any teardown!
    let _rel_guard = ZReleaseGuard(Arc::clone(&release));

    {
        let match_path = dir_z1_u16.clone();
        let ent = Arc::clone(&entered);
        let rel = Arc::clone(&release);
        let fired = Arc::new(AtomicBool::new(false));
        server.set_directory_hook_for_testing(Some(Arc::new(move |point, path| {
            if point == UiServerDirectoryHookPoint::AfterInsertBeforeWatchRegister
                && windows_path_equal_u16(path, &match_path)
                && !fired.swap(true, Ordering::AcqRel)
            {
                *ent.0.lock() = true;
                ent.1.notify_all();
                let mut g = rel.0.lock();
                while !*g {
                    rel.1.wait(&mut g);
                }
            }
        })));
    }

    assert!(server.start(sid, Some(&pipe_name)));
    server.publish_snapshot();

    let client = connect_pipe_client(&pipe_name);
    let dl = Instant::now() + Duration::from_secs(5);
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::Subscribe.to_u16(),
        &[],
        None,
        Some(dl),
    ));
    let _ = read_ui_frame_timeout(&client, Duration::from_secs(2)).expect("SubscribeAck");
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::RequestDirectory.to_u16(),
        &RequestDirectoryPayload {
            path: dir_z1_u16.clone(),
        }
        .encode()
        .unwrap(),
        None,
        Some(dl),
    ));

    {
        let wait_dl = Instant::now() + Duration::from_secs(5);
        let mut g = entered.0.lock();
        while !*g {
            assert!(!entered.1.wait_until(&mut g, wait_dl).timed_out());
        }
    }

    // Begin `server.stop()` while directory worker is paused right before watch registration.
    let srv_stop = Arc::clone(&server);
    let stop_handle = thread::spawn(move || {
        srv_stop.stop();
    });
    // Give `stop()` time to run `listener.stop()` and reach worker join / watch teardown.
    thread::sleep(Duration::from_millis(80));
    drop(client);

    // Resume the paused directory worker!
    {
        *release.0.lock() = true;
        release.1.notify_all();
    }
    stop_handle.join().expect("stop thread");
    assert_eq!(
        watcher.active_watch_count(),
        0,
        "Z1 violation: late directory watch survived UiServer::stop()!"
    );

    publisher.stop();
    pipeline.close();

    let weak_server = Arc::downgrade(&server);
    let weak_watcher = Arc::downgrade(&watcher);
    let weak_vm = Arc::downgrade(&vm);
    let weak_crawler = Arc::downgrade(&crawler);
    drop(server);
    drop(watcher);
    drop(vm);
    drop(crawler);
    drop(conn);
    drop(publisher);
    drop(pipeline);

    assert!(
        weak_server.upgrade().is_none(),
        "Z1 violation: UiServer retained after stop()!"
    );
    assert!(
        weak_watcher.upgrade().is_none(),
        "Z1 violation: DirectoryWatcher retained after stop()!"
    );
    assert!(weak_vm.upgrade().is_none());
    assert!(weak_crawler.upgrade().is_none());

    // --- Part B (Z2): Repeated full-graph start/stop with wired callbacks releases all owners & handles ---
    let run_full_graph_cycle = |cycle: usize| {
        let c_tmp = TempDir::new().expect("cycle tempdir");
        let c_db = c_tmp.path().join("z2.db");
        let c_dir = c_tmp.path().join("watched");
        fs::create_dir_all(&c_dir).expect("c_dir");
        let c_dir_u16 = to_u16(&c_dir.to_string_lossy());

        let c_tok = unique_token(&format!("z2_c{cycle}"));
        let c_pipe = format!(r"\\.\pipe\FastFiles.Z2.{c_tok}");
        let c_snap = format!(r"Local\FastFiles.Z2Snap.{c_tok}");

        let p = Arc::new(IndexPipeline::new());
        assert!(p.open(&c_db.to_string_lossy(), None));
        let sp = Arc::new(SnapshotPublisher::new());
        assert!(sp.start(sid, Some(&c_snap)));
        let w = Arc::new(DirectoryWatcher::new());
        let cn = Arc::new(PrivilegedConnection::new());
        let v = Arc::new(VolumeSessionManager::new(Arc::clone(&cn), Arc::clone(&p)));
        let cr = Arc::new(BackgroundVolumeCrawler::new(Arc::clone(&p), Arc::clone(&v)));
        let s = Arc::new(UiServer::new(
            Arc::clone(&p),
            Arc::clone(&sp),
            Arc::clone(&w),
            Arc::clone(&v),
            Arc::clone(&cr),
        ));

        // Intentionally wire callbacks mimicking `main.rs` (including strong Arc captures!)
        // to prove `UiServer::stop()` breaks ALL producer callback cycles deterministically.
        {
            let srv_ref = Arc::clone(&s);
            v.set_snapshot_publish_callback(Some(Arc::new(move || {
                srv_ref.publish_snapshot();
            })));
        }
        {
            let srv_ref = Arc::clone(&s);
            v.set_volume_status_change_callback(Some(Arc::new(move |statuses| {
                srv_ref.broadcast_volume_status(statuses);
            })));
        }
        {
            let srv_ref = Arc::clone(&s);
            cr.set_snapshot_publish_callback(Some(Arc::new(move || {
                srv_ref.publish_snapshot();
            })));
        }

        assert!(s.start(sid, Some(&c_pipe)));
        s.publish_snapshot();

        // Exercise a real client + directory watch on each cycle.
        let cli = connect_pipe_client(&c_pipe);
        let c_dl = Instant::now() + Duration::from_secs(4);
        assert!(PipeFraming::write_frame_overlapped(
            &cli,
            UiMessageType::Subscribe.to_u16(),
            &[],
            None,
            Some(c_dl),
        ));
        let _ = read_ui_frame_timeout(&cli, Duration::from_secs(2)).expect("SubscribeAck");
        assert!(PipeFraming::write_frame_overlapped(
            &cli,
            UiMessageType::RequestDirectory.to_u16(),
            &RequestDirectoryPayload {
                path: c_dir_u16.clone(),
            }
            .encode()
            .unwrap(),
            None,
            Some(c_dl),
        ));
        let w_dl = Instant::now() + Duration::from_secs(3);
        while !w.is_watching(&c_dir_u16) && Instant::now() < w_dl {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(w.is_watching(&c_dir_u16));

        drop(cli);
        cr.stop();
        s.stop();
        v.stop();
        w.unwatch_all();
        sp.stop();
        p.close();
        assert_eq!(w.active_watch_count(), 0);

        let ws = Arc::downgrade(&s);
        let ww = Arc::downgrade(&w);
        let wv = Arc::downgrade(&v);
        let wc = Arc::downgrade(&cr);
        let wp = Arc::downgrade(&p);
        drop(s);
        drop(w);
        drop(v);
        drop(cr);
        drop(cn);
        drop(sp);
        drop(p);

        assert!(
            ws.upgrade().is_none(),
            "Z2 violation (cycle {cycle}): UiServer retained by callback cycle!"
        );
        assert!(
            ww.upgrade().is_none(),
            "Z2 violation (cycle {cycle}): DirectoryWatcher retained!"
        );
        assert!(
            wv.upgrade().is_none(),
            "Z2 violation (cycle {cycle}): VolumeSessionManager retained!"
        );
        assert!(
            wc.upgrade().is_none(),
            "Z2 violation (cycle {cycle}): BackgroundVolumeCrawler retained!"
        );
        assert!(
            wp.upgrade().is_none(),
            "Z2 violation (cycle {cycle}): IndexPipeline retained!"
        );
    };

    // Warm up cycle 0, measure handle baseline, then repeat 5 cycles in-process.
    run_full_graph_cycle(0);
    let baseline_handles = z_current_process_handle_count();
    for cycle in 1..=5 {
        run_full_graph_cycle(cycle);
    }
    // The count is process-wide and other tests run in parallel, so only a lasting excess is a leak.
    let settled_by = Instant::now() + Duration::from_secs(10);
    let mut after_handles = z_current_process_handle_count();
    while after_handles > baseline_handles + 8 && Instant::now() < settled_by {
        thread::sleep(Duration::from_millis(50));
        after_handles = z_current_process_handle_count();
    }
    assert!(
        after_handles <= baseline_handles + 8,
        "Z2 handle leak across repeated full-graph cycles: baseline={baseline_handles}, after={after_handles}"
    );
}

/// Z3: Reversed watch registrations AND subtree release racing a newer post-release
/// registration MUST preserve the newer owner and deliver its next filesystem notification.
#[test]
fn z3_reversed_watch_registration_and_release_preserve_newer_owner() {
    use ff_engine::ui_server::UiServerDirectoryHookPoint;
    use ff_protocol::ui_protocol::{
        ReleaseDirectoryWatchesAckPayload, serialize_release_directory_watches_request,
    };
    use ff_protocol::windows_path::windows_path_equal_u16;

    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("z3.db");
    let dir_rev = tmp.path().join("rev_dir");
    let dir_rel = tmp.path().join("rel_dir");
    fs::create_dir_all(&dir_rev).expect("dir_rev");
    fs::create_dir_all(&dir_rel).expect("dir_rel");
    fs::write(dir_rev.join("v1.txt"), b"1").expect("v1");
    fs::write(dir_rel.join("initial.txt"), b"0").expect("initial");

    let dir_rev_u16 = to_u16(&dir_rev.to_string_lossy());
    let dir_rel_u16 = to_u16(&dir_rel.to_string_lossy());

    let pipeline = Arc::new(IndexPipeline::new());
    assert!(pipeline.open(&db_path.to_string_lossy(), None));
    let harness = UiHarness::start("z3_races", Arc::clone(&pipeline));
    let client = connect_pipe_client(&harness.pipe_name);
    let dl = Instant::now() + Duration::from_secs(10);
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::Subscribe.to_u16(),
        &[],
        None,
        Some(dl),
    ));
    let ack_frame = read_ui_frame_timeout(&client, Duration::from_secs(2)).expect("SubscribeAck");
    let ack = SubscribeAckPayload::decode(&ack_frame.payload).expect("decode SubscribeAck");
    let base_prefix = String::from_utf16_lossy(&ack.section_name);

    let read_latest_snap = || {
        let g = harness.snapshot_publisher.current_generation();
        let sec = format!("{base_prefix}.{g}");
        read_mapped_snapshot_section(&sec, g).expect("map snap")
    };

    // --- Part A: Old registration (token 1) pauses at AfterInsertBeforeWatchRegister while
    //     newer registration (token 2) completes; releasing token 1 MUST NOT destroy token 2! ---
    let rev_entered = Arc::new((parking_lot::Mutex::new(false), parking_lot::Condvar::new()));
    let rev_release = Arc::new((parking_lot::Mutex::new(false), parking_lot::Condvar::new()));
    let _g_rev = ZReleaseGuard(Arc::clone(&rev_release));
    {
        let match_p = dir_rev_u16.clone();
        let ent = Arc::clone(&rev_entered);
        let rel = Arc::clone(&rev_release);
        let count = Arc::new(AtomicUsize::new(0));
        harness
            .server
            .set_directory_hook_for_testing(Some(Arc::new(move |point, path| {
                if point == UiServerDirectoryHookPoint::AfterInsertBeforeWatchRegister
                    && windows_path_equal_u16(path, &match_p)
                    && count.fetch_add(1, Ordering::AcqRel) == 0
                {
                    *ent.0.lock() = true;
                    ent.1.notify_all();
                    let mut g = rel.0.lock();
                    while !*g {
                        rel.1.wait(&mut g);
                    }
                }
            })));
    }

    // Request #1 (token 1) pauses before watch registration.
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::RequestDirectory.to_u16(),
        &RequestDirectoryPayload {
            path: dir_rev_u16.clone(),
        }
        .encode()
        .unwrap(),
        None,
        Some(dl),
    ));
    {
        let w_dl = Instant::now() + Duration::from_secs(5);
        let mut g = rev_entered.0.lock();
        while !*g {
            assert!(!rev_entered.1.wait_until(&mut g, w_dl).timed_out());
        }
    }
    let tok1 = harness
        .server
        .current_watch_owner_token_for_testing(&dir_rev_u16)
        .expect("token 1");

    // Mutate directory so Request #2 produces changed content -> allocates newer owner token 2!
    fs::write(dir_rev.join("v2.txt"), b"2").expect("v2");
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::RequestDirectory.to_u16(),
        &RequestDirectoryPayload {
            path: dir_rev_u16.clone(),
        }
        .encode()
        .unwrap(),
        None,
        Some(dl),
    ));
    let w_dl = Instant::now() + Duration::from_secs(5);
    while harness
        .server
        .current_watch_owner_token_for_testing(&dir_rev_u16)
        .is_none_or(|t| t <= tok1)
        || !harness.server.is_path_watched_for_testing(&dir_rev_u16)
    {
        assert!(Instant::now() < w_dl, "timed out waiting for newer owner 2");
        thread::sleep(Duration::from_millis(10));
    }

    // Release older Worker 1!
    {
        *rev_release.0.lock() = true;
        rev_release.1.notify_all();
    }
    thread::sleep(Duration::from_millis(80));
    assert!(
        harness.server.is_path_watched_for_testing(&dir_rev_u16),
        "Z3 violation: stale Worker 1 destroyed newer Worker 2's watch!"
    );

    // Verify a subsequent real filesystem change reaches owner 2 and updates the snapshot!
    fs::write(dir_rev.join("after_reversal.txt"), b"3").expect("after_reversal");
    let wait_live = Instant::now() + Duration::from_secs(5);
    let mut saw_reversal_file = false;
    while Instant::now() < wait_live {
        let snap = read_latest_snap();
        if let Some((_, d)) = snap
            .iter()
            .find(|(p, _)| windows_path_equal_u16(p, &dir_rev_u16))
            && d.entries
                .iter()
                .any(|e| String::from_utf16_lossy(&e.name) == "after_reversal.txt")
        {
            saw_reversal_file = true;
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        saw_reversal_file,
        "Z3 violation: newer watch did not deliver subsequent notification after owner reversal!"
    );

    // --- Part B: Release pauses at BeforeReleaseUnwatch while a NEW post-release registration
    //     installs a newer watch on `dir_rel`; resuming release MUST NOT sweep the newer watch! ---
    harness.server.set_directory_hook_for_testing(None);
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::RequestDirectory.to_u16(),
        &RequestDirectoryPayload {
            path: dir_rel_u16.clone(),
        }
        .encode()
        .unwrap(),
        None,
        Some(dl),
    ));
    let w_dl = Instant::now() + Duration::from_secs(5);
    while !harness.server.is_path_watched_for_testing(&dir_rel_u16) {
        assert!(Instant::now() < w_dl);
        thread::sleep(Duration::from_millis(10));
    }
    let rel_old_tok = harness
        .server
        .current_watch_owner_token_for_testing(&dir_rel_u16)
        .expect("old rel token");

    let rel_entered = Arc::new((parking_lot::Mutex::new(false), parking_lot::Condvar::new()));
    let rel_release = Arc::new((parking_lot::Mutex::new(false), parking_lot::Condvar::new()));
    let _g_rel = ZReleaseGuard(Arc::clone(&rel_release));
    {
        let match_p = dir_rel_u16.clone();
        let ent = Arc::clone(&rel_entered);
        let rel = Arc::clone(&rel_release);
        let fired = Arc::new(AtomicBool::new(false));
        harness
            .server
            .set_directory_hook_for_testing(Some(Arc::new(move |point, path| {
                if point == UiServerDirectoryHookPoint::BeforeReleaseUnwatch
                    && windows_path_equal_u16(path, &match_p)
                    && !fired.swap(true, Ordering::AcqRel)
                {
                    *ent.0.lock() = true;
                    ent.1.notify_all();
                    let mut g = rel.0.lock();
                    while !*g {
                        rel.1.wait(&mut g);
                    }
                }
            })));
    }

    // Client 1 sends ReleaseDirectoryWatches([dir_rel]) -> pauses at BeforeReleaseUnwatch!
    let rel_payload =
        serialize_release_directory_watches_request(88, std::slice::from_ref(&dir_rel_u16))
            .unwrap();
    assert!(PipeFraming::write_frame_overlapped(
        &client,
        UiMessageType::ReleaseDirectoryWatches.to_u16(),
        &rel_payload,
        None,
        Some(dl),
    ));
    {
        let w_dl = Instant::now() + Duration::from_secs(5);
        let mut g = rel_entered.0.lock();
        while !*g {
            assert!(!rel_entered.1.wait_until(&mut g, w_dl).timed_out());
        }
    }

    // Second client submits a fresh RequestDirectory(dir_rel) AFTER working_set unlocked!
    let client2 = connect_pipe_client(&harness.pipe_name);
    assert!(PipeFraming::write_frame_overlapped(
        &client2,
        UiMessageType::Subscribe.to_u16(),
        &[],
        None,
        Some(dl),
    ));
    let _ = read_ui_frame_timeout(&client2, Duration::from_secs(2)).expect("SubscribeAck2");
    // Write a marker file so Worker 2's post-release request produces a fresh snapshot generation
    // once its watch registration completes and is armed!
    fs::write(dir_rel.join("post_release_installed.txt"), b"1").expect("post_release_installed");
    assert!(PipeFraming::write_frame_overlapped(
        &client2,
        UiMessageType::RequestDirectory.to_u16(),
        &RequestDirectoryPayload {
            path: dir_rel_u16.clone(),
        }
        .encode()
        .unwrap(),
        None,
        Some(dl),
    ));
    let w_dl = Instant::now() + Duration::from_secs(5);
    loop {
        let tok_ready = harness
            .server
            .current_watch_owner_token_for_testing(&dir_rel_u16)
            .is_some_and(|t| t > rel_old_tok);
        let snap_ready = tok_ready
            && read_latest_snap()
                .iter()
                .find(|(p, _)| windows_path_equal_u16(p, &dir_rel_u16))
                .is_some_and(|(_, d)| {
                    d.entries
                        .iter()
                        .any(|e| String::from_utf16_lossy(&e.name) == "post_release_installed.txt")
                });
        if snap_ready {
            break;
        }
        assert!(
            Instant::now() < w_dl,
            "timed out waiting for post-release owner and armed watch"
        );
        thread::sleep(Duration::from_millis(10));
    }

    // Resume the paused subtree release!
    {
        *rel_release.0.lock() = true;
        rel_release.1.notify_all();
    }
    // Wait for ReleaseDirectoryWatchesAck on client 1.
    let ack_dl = Instant::now() + Duration::from_secs(5);
    let mut got_ack = false;
    while Instant::now() < ack_dl {
        if let Some(f) = read_ui_frame_timeout(&client, Duration::from_millis(300))
            && f.header.message_type == UiMessageType::ReleaseDirectoryWatchesAck.to_u16()
        {
            let dec = ReleaseDirectoryWatchesAckPayload::decode(&f.payload).unwrap();
            if dec.request_id == 88 {
                got_ack = true;
                break;
            }
        }
    }
    assert!(got_ack);
    assert!(
        harness.server.is_path_watched_for_testing(&dir_rel_u16),
        "Z3 violation: subtree release swept newer post-release watch!"
    );

    // Verify next filesystem change reaches the post-release watch!
    fs::write(dir_rel.join("after_release_race.txt"), b"ok").expect("after_release_race");
    let wait_live2 = Instant::now() + Duration::from_secs(5);
    let mut saw_rel_file = false;
    while Instant::now() < wait_live2 {
        let snap = read_latest_snap();
        if let Some((_, d)) = snap
            .iter()
            .find(|(p, _)| windows_path_equal_u16(p, &dir_rel_u16))
            && d.entries
                .iter()
                .any(|e| String::from_utf16_lossy(&e.name) == "after_release_race.txt")
        {
            saw_rel_file = true;
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        saw_rel_file,
        "Z3 violation: post-release watch did not receive subsequent notification!"
    );

    drop(client2);
    drop(client);
}

/// Z4: Zero directory worker startup must roll back explicitly; under blocked workers +
/// 32-entry queue overflow + shared failing path from 2 clients, displaced requesters and
/// BOTH shared requesters receive explicit `DirectoryError` and unrelated requests recover.
#[test]
fn z4_directory_queue_pressure_shared_failing_path_and_zero_worker_startup() {
    use ff_engine::ui_server::UiServerWorkerKind;
    use ff_protocol::snapshot_format::DirectoryEnumerationStatus;
    use ff_protocol::ui_protocol::{DirectoryErrorPayload, DirectoryErrorReason};
    use ff_protocol::windows_path::windows_path_equal_u16;

    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("z4.db");
    let sid = current_session_id();

    // --- Part A: Zero directory worker startup must fail closed and roll back cleanly! ---
    {
        let tok = unique_token("z4_zero_workers");
        let pipe_name = format!(r"\\.\pipe\FastFiles.Z4Zero.{tok}");
        let snap_prefix = format!(r"Local\FastFiles.Z4ZeroSnap.{tok}");
        let p = Arc::new(IndexPipeline::new());
        assert!(p.open(&db_path.to_string_lossy(), None));
        let sp = Arc::new(SnapshotPublisher::new());
        assert!(sp.start(sid, Some(&snap_prefix)));
        let w = Arc::new(DirectoryWatcher::new());
        let cn = Arc::new(PrivilegedConnection::new());
        let v = Arc::new(VolumeSessionManager::new(Arc::clone(&cn), Arc::clone(&p)));
        let cr = Arc::new(BackgroundVolumeCrawler::new(Arc::clone(&p), Arc::clone(&v)));
        let s = Arc::new(UiServer::new(
            Arc::clone(&p),
            Arc::clone(&sp),
            Arc::clone(&w),
            Arc::clone(&v),
            Arc::clone(&cr),
        ));
        s.set_spawn_fault_injector_for_testing(Some(Arc::new(|kind| {
            kind == UiServerWorkerKind::DirectoryWorker
        })));
        assert!(
            !s.start(sid, Some(&pipe_name)),
            "Z4 violation: UiServer::start() succeeded with zero directory workers!"
        );
        sp.stop();
        p.close();
        let weak_s = Arc::downgrade(&s);
        drop(s);
        drop(w);
        drop(v);
        drop(cr);
        drop(cn);
        drop(sp);
        drop(p);
        assert!(weak_s.upgrade().is_none());
    }

    // --- Part B: Block all 4 directory workers, add shared failing path from 2 clients,
    //     fill 32-entry queue (evicting oldest), verify explicit errors & recovery ---
    let pipeline = Arc::new(IndexPipeline::new());
    assert!(pipeline.open(&db_path.to_string_lossy(), None));
    let harness = UiHarness::start("z4_queue", Arc::clone(&pipeline));

    let block_dirs: Vec<Vec<u16>> = (0..4)
        .map(|i| {
            let d = tmp.path().join(format!("block_{i}"));
            fs::create_dir_all(&d).unwrap();
            to_u16(&d.to_string_lossy())
        })
        .collect();
    let evicted_dir = tmp.path().join("evicted_first");
    fs::create_dir_all(&evicted_dir).unwrap();
    let evicted_u16 = to_u16(&evicted_dir.to_string_lossy());

    let shared_fail_dir = tmp.path().join("shared_fail");
    fs::create_dir_all(&shared_fail_dir).unwrap();
    let shared_fail_u16 = to_u16(&shared_fail_dir.to_string_lossy());

    let flood_dirs: Vec<Vec<u16>> = (0..31)
        .map(|i| {
            let d = tmp.path().join(format!("flood_{i}"));
            fs::create_dir_all(&d).unwrap();
            to_u16(&d.to_string_lossy())
        })
        .collect();
    let healthy_dir = tmp.path().join("healthy_recover");
    fs::create_dir_all(&healthy_dir).unwrap();
    fs::write(healthy_dir.join("ok.txt"), b"ok").unwrap();
    let healthy_u16 = to_u16(&healthy_dir.to_string_lossy());

    let workers_blocked = Arc::new((parking_lot::Mutex::new(0usize), parking_lot::Condvar::new()));
    let workers_release = Arc::new((parking_lot::Mutex::new(false), parking_lot::Condvar::new()));
    let _g_rel = ZReleaseGuard(Arc::clone(&workers_release));

    {
        let b_dirs = block_dirs.clone();
        let sf = shared_fail_u16.clone();
        let wb = Arc::clone(&workers_blocked);
        let wr = Arc::clone(&workers_release);
        harness
            .server
            .set_directory_enumerator_fault_injector_for_testing(Some(Arc::new(move |path| {
                if b_dirs.iter().any(|b| windows_path_equal_u16(b, path)) {
                    {
                        let mut c = wb.0.lock();
                        *c += 1;
                        wb.1.notify_all();
                    }
                    let mut g = wr.0.lock();
                    while !*g {
                        wr.1.wait(&mut g);
                    }
                    return None;
                }
                if windows_path_equal_u16(&sf, path) {
                    return Some(DirectoryEnumerationStatus::AccessDenied);
                }
                None
            })));
    }

    let c1 = connect_pipe_client(&harness.pipe_name);
    let c2 = connect_pipe_client(&harness.pipe_name);
    let dl = Instant::now() + Duration::from_secs(10);
    for c in [&c1, &c2] {
        assert!(PipeFraming::write_frame_overlapped(
            c,
            UiMessageType::Subscribe.to_u16(),
            &[],
            None,
            Some(dl),
        ));
    }
    let ack1 = read_ui_frame_timeout(&c1, Duration::from_secs(2)).expect("SubscribeAck c1");
    let _ = read_ui_frame_timeout(&c2, Duration::from_secs(2)).expect("SubscribeAck c2");
    let base_prefix = String::from_utf16_lossy(
        &SubscribeAckPayload::decode(&ack1.payload)
            .unwrap()
            .section_name,
    );

    let send_dir = |cli: &OwnedHandle, path: &[u16]| {
        assert!(PipeFraming::write_frame_overlapped(
            cli,
            UiMessageType::RequestDirectory.to_u16(),
            &RequestDirectoryPayload {
                path: path.to_vec(),
            }
            .encode()
            .unwrap(),
            None,
            Some(dl),
        ));
    };

    // 1) Occupy all 4 directory workers!
    for b in &block_dirs {
        send_dir(&c1, b);
    }
    {
        let w_dl = Instant::now() + Duration::from_secs(5);
        let mut c = workers_blocked.0.lock();
        while *c < 4 {
            assert!(!workers_blocked.1.wait_until(&mut c, w_dl).timed_out());
        }
    }

    // 2) Queue `evicted_u16` (slot 1), then `shared_fail_u16` from BOTH c1 and c2 (slot 2),
    //    then 31 flood dirs (total 33 distinct queued paths -> evicts `evicted_u16`!).
    // Two pipes have no common order, so an answered request on each proves what was dispatched.
    let dispatched = |cli: &OwnedHandle| {
        assert!(PipeFraming::write_frame_overlapped(
            cli,
            UiMessageType::RequestFolderAggregate.to_u16(),
            &RequestFolderAggregatePayload {
                request_id: 1,
                volume_row_id: 0,
                parent_frn_low: 0,
                parent_frn_high: 0,
            }
            .to_le_bytes(),
            None,
            Some(dl),
        ));
        while read_ui_frame_timeout(cli, Duration::from_secs(2))
            .expect("aggregate answer")
            .header
            .message_type
            != UiMessageType::FolderAggregateResultV2.to_u16()
        {}
    };
    send_dir(&c1, &evicted_u16);
    send_dir(&c1, &shared_fail_u16);
    dispatched(&c1);
    send_dir(&c2, &shared_fail_u16);
    dispatched(&c2);
    for f in &flood_dirs {
        send_dir(&c1, f);
    }

    // Verify `c1` receives explicit DirectoryError for the displaced `evicted_u16`!
    let mut c1_saw_evicted_err = false;
    let mut c1_saw_shared_err = false;
    let mut c2_saw_shared_err = false;

    let ev_dl = Instant::now() + Duration::from_secs(4);
    while !c1_saw_evicted_err && Instant::now() < ev_dl {
        if let Some(frame) = read_ui_frame_timeout(&c1, Duration::from_millis(250))
            && frame.header.message_type == UiMessageType::DirectoryError.to_u16()
            && let Some(err) = DirectoryErrorPayload::decode(&frame.payload)
            && windows_path_equal_u16(&err.path, &evicted_u16)
        {
            assert_eq!(err.reason, DirectoryErrorReason::EnumerationFailed);
            c1_saw_evicted_err = true;
        }
    }
    assert!(
        c1_saw_evicted_err,
        "Z4 violation: displaced queued directory request was silently dropped without error!"
    );

    // 3) Unblock workers so `shared_fail_u16` executes -> BOTH c1 and c2 MUST get AccessDenied!
    {
        *workers_release.0.lock() = true;
        workers_release.1.notify_all();
    }
    let sf_dl = Instant::now() + Duration::from_secs(8);
    while (!c1_saw_shared_err || !c2_saw_shared_err) && Instant::now() < sf_dl {
        if !c1_saw_shared_err
            && let Some(frame) = read_ui_frame_timeout(&c1, Duration::from_millis(150))
            && frame.header.message_type == UiMessageType::DirectoryError.to_u16()
            && let Some(err) = DirectoryErrorPayload::decode(&frame.payload)
            && windows_path_equal_u16(&err.path, &shared_fail_u16)
        {
            assert_eq!(err.reason, DirectoryErrorReason::AccessDenied);
            c1_saw_shared_err = true;
        }
        if !c2_saw_shared_err
            && let Some(frame) = read_ui_frame_timeout(&c2, Duration::from_millis(150))
            && frame.header.message_type == UiMessageType::DirectoryError.to_u16()
            && let Some(err) = DirectoryErrorPayload::decode(&frame.payload)
            && windows_path_equal_u16(&err.path, &shared_fail_u16)
        {
            assert_eq!(err.reason, DirectoryErrorReason::AccessDenied);
            c2_saw_shared_err = true;
        }
    }
    assert!(
        c1_saw_shared_err && c2_saw_shared_err,
        "Z4 violation: shared failing path did not notify both requesters (c1={c1_saw_shared_err}, c2={c2_saw_shared_err})!"
    );

    // 4) Unrelated healthy request recovers cleanly!
    send_dir(&c2, &healthy_u16);
    let rec_dl = Instant::now() + Duration::from_secs(5);
    let mut recovered = false;
    while Instant::now() < rec_dl {
        let g = harness.snapshot_publisher.current_generation();
        if let Some(snap) = read_mapped_snapshot_section(&format!("{base_prefix}.{g}"), g)
            && let Some((_, d)) = snap
                .iter()
                .find(|(p, _)| windows_path_equal_u16(p, &healthy_u16))
            && d.status == DirectoryEnumerationStatus::Success
            && d.entries
                .iter()
                .any(|e| String::from_utf16_lossy(&e.name) == "ok.txt")
        {
            recovered = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        recovered,
        "Z4 violation: unrelated healthy directory did not recover after queue pressure!"
    );

    drop(c2);
    drop(c1);
}

/// Y1 & Y2:
/// - Y1: When the last subscriber disconnects and a new caller arrives AFTER cancellation is
///   observed but BEFORE `finish_job` runs, the new caller MUST receive a fresh traversal result
///   (or terminal failure) — never silently dropped.
/// - Y2: When a second subscriber arrives AFTER a committed subtree edit while an older read
///   traversal is suspended, it MUST NOT inherit pre-commit totals as current.
#[test]
fn y1_y2_aggregate_cancellation_gap_and_committed_subtree_revision_fencing() {
    use ff_engine::ui_server::UiServerAggregateHookPoint;

    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("y1_y2.db");
    let pipeline = Arc::new(IndexPipeline::new());
    assert!(pipeline.open(&db_path.to_string_lossy(), None));

    let vol_key = VolumeKey::new([0x71; 16], 0x7171_0001);
    let vol_id = pipeline.resolve_volume(&vol_key);
    assert!(pipeline.set_volume_available(vol_id, true, 1));

    // Build folder 100 with 2 subfolders (101, 102) and 2 files so traversal spans >1 batch
    // and can be deterministically paused at `aggregate_batch_hook`.
    let mut records = vec![
        make_mft_v2(5, 5, "Y:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
        make_mft_v2(100, 5, "RootFolder", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
        make_mft_v2(101, 100, "SubA", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
        make_mft_v2(102, 100, "SubB", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
        make_mft_v2(201, 101, "a.bin", 100, 4096, K_FILE_ATTRIBUTE_ARCHIVE),
        make_mft_v2(202, 102, "b.bin", 200, 4096, K_FILE_ATTRIBUTE_ARCHIVE),
    ];
    // Add a few deeper subdirs so multi-batch walk reliably triggers batch hook.
    for d in 0..80u64 {
        records.push(make_mft_v2(
            300 + d,
            101,
            &format!("sub_{d}"),
            0,
            0,
            K_FILE_ATTRIBUTE_DIRECTORY,
        ));
    }
    assert!(pipeline.apply_mft_batch_v2(vol_id, &records));

    let harness = UiHarness::start("y1_y2", Arc::clone(&pipeline));
    let dl = Instant::now() + Duration::from_secs(15);

    let send_agg = |cli: &OwnedHandle, req_id: u64, frn: u64| {
        let p = RequestFolderAggregatePayload {
            request_id: req_id,
            volume_row_id: vol_id.0,
            parent_frn_low: frn,
            parent_frn_high: 0,
        };
        assert!(PipeFraming::write_frame_overlapped(
            cli,
            UiMessageType::RequestFolderAggregate.to_u16(),
            &p.to_le_bytes(),
            None,
            Some(dl),
        ));
    };

    let read_agg = |cli: &OwnedHandle,
                    expected_id: u64,
                    timeout: Duration|
     -> Option<FolderAggregateResultV2Payload> {
        let end = Instant::now() + timeout;
        while Instant::now() < end {
            if let Some(f) = read_ui_frame_timeout(cli, Duration::from_millis(200))
                && f.header.message_type == UiMessageType::FolderAggregateResultV2.to_u16()
            {
                let dec = FolderAggregateResultV2Payload::decode(&f.payload).unwrap();
                if dec.request_id == expected_id {
                    return Some(dec);
                }
            }
        }
        None
    };

    // --- Part A (Y1): Pause after cancellation observed and before finish_job ---
    let batch_entered = Arc::new((parking_lot::Mutex::new(false), parking_lot::Condvar::new()));
    let batch_release = Arc::new((parking_lot::Mutex::new(false), parking_lot::Condvar::new()));
    let cancel_entered = Arc::new((parking_lot::Mutex::new(false), parking_lot::Condvar::new()));
    let cancel_release = Arc::new((parking_lot::Mutex::new(false), parking_lot::Condvar::new()));
    let _g_b = ZReleaseGuard(Arc::clone(&batch_release));
    let _g_c = ZReleaseGuard(Arc::clone(&cancel_release));

    {
        let be = Arc::clone(&batch_entered);
        let br = Arc::clone(&batch_release);
        let fired = Arc::new(AtomicBool::new(false));
        pipeline.set_aggregate_batch_hook_for_testing(Some(Arc::new(move |vid, frn, _batch| {
            if vid == vol_id && frn == FileId::from_ntfs(100) && !fired.swap(true, Ordering::AcqRel)
            {
                *be.0.lock() = true;
                be.1.notify_all();
                let mut g = br.0.lock();
                while !*g {
                    br.1.wait(&mut g);
                }
            }
        })));
    }
    {
        let ce = Arc::clone(&cancel_entered);
        let cr = Arc::clone(&cancel_release);
        let fired = Arc::new(AtomicBool::new(false));
        harness
            .server
            .set_aggregate_hook_for_testing(Some(Arc::new(move |point, _seq| {
                if point == UiServerAggregateHookPoint::AfterCancelObservedBeforeFinish
                    && !fired.swap(true, Ordering::AcqRel)
                {
                    *ce.0.lock() = true;
                    ce.1.notify_all();
                    let mut g = cr.0.lock();
                    while !*g {
                        cr.1.wait(&mut g);
                    }
                }
            })));
    }

    let c1 = connect_pipe_client(&harness.pipe_name);
    let c2 = connect_pipe_client(&harness.pipe_name);
    for c in [&c1, &c2] {
        assert!(PipeFraming::write_frame_overlapped(
            c,
            UiMessageType::Subscribe.to_u16(),
            &[],
            None,
            Some(dl),
        ));
        let _ = read_ui_frame_timeout(c, Duration::from_secs(2)).expect("SubscribeAck");
    }

    // c1 starts traversal -> pauses in batch hook.
    send_agg(&c1, 1, 100);
    {
        let w_dl = Instant::now() + Duration::from_secs(5);
        let mut g = batch_entered.0.lock();
        while !*g {
            assert!(!batch_entered.1.wait_until(&mut g, w_dl).timed_out());
        }
    }

    // Disconnect c1 (last subscriber!), wait for server to observe disconnect, then release batch hook
    // so worker sees cancellation and pauses at `AfterCancelObservedBeforeFinish`!
    drop(c1);
    let wait_disc = Instant::now() + Duration::from_secs(3);
    while harness.server.active_client_count() > 1 && Instant::now() < wait_disc {
        thread::sleep(Duration::from_millis(10));
    }
    {
        *batch_release.0.lock() = true;
        batch_release.1.notify_all();
    }
    {
        let w_dl = Instant::now() + Duration::from_secs(5);
        let mut g = cancel_entered.0.lock();
        while !*g {
            assert!(!cancel_entered.1.wait_until(&mut g, w_dl).timed_out());
        }
    }

    // Now c2 requests the EXACT same folder 100 during the cancellation gap!
    send_agg(&c2, 2, 100);
    thread::sleep(Duration::from_millis(40));
    {
        *cancel_release.0.lock() = true;
        cancel_release.1.notify_all();
    }

    let direct_pre = pipeline
        .get_folder_aggregate_until(vol_id, FileId::from_ntfs(100), &|| false)
        .0
        .expect("direct pre");
    let c2_reply = read_agg(&c2, 2, Duration::from_secs(4))
        .expect("Y1 violation: c2 arriving in cancellation gap received NO reply!");
    assert_eq!(c2_reply.status, FolderAggregateStatus::Resolved);
    assert_eq!(c2_reply.item_count, direct_pre.item_count);
    assert_eq!(c2_reply.total_size_bytes, direct_pre.total_size_bytes);

    // --- Part B (Y2): Committed subtree edit while older traversal is suspended ---
    harness.server.set_aggregate_hook_for_testing(None);
    let y2_entered = Arc::new((parking_lot::Mutex::new(false), parking_lot::Condvar::new()));
    let y2_release = Arc::new((parking_lot::Mutex::new(false), parking_lot::Condvar::new()));
    let _g_y2 = ZReleaseGuard(Arc::clone(&y2_release));
    {
        let ent = Arc::clone(&y2_entered);
        let rel = Arc::clone(&y2_release);
        let fired = Arc::new(AtomicBool::new(false));
        pipeline.set_aggregate_batch_hook_for_testing(Some(Arc::new(move |vid, frn, _batch| {
            if vid == vol_id && frn == FileId::from_ntfs(100) && !fired.swap(true, Ordering::AcqRel)
            {
                *ent.0.lock() = true;
                ent.1.notify_all();
                let mut g = rel.0.lock();
                while !*g {
                    rel.1.wait(&mut g);
                }
            }
        })));
    }

    let c3 = connect_pipe_client(&harness.pipe_name);
    assert!(PipeFraming::write_frame_overlapped(
        &c3,
        UiMessageType::Subscribe.to_u16(),
        &[],
        None,
        Some(dl),
    ));
    let _ = read_ui_frame_timeout(&c3, Duration::from_secs(2)).expect("SubscribeAck c3");

    // c2 starts pre-commit traversal -> pauses mid-walk holding pre-commit WAL read session.
    send_agg(&c2, 10, 100);
    {
        let w_dl = Instant::now() + Duration::from_secs(5);
        let mut g = y2_entered.0.lock();
        while !*g {
            assert!(!y2_entered.1.wait_until(&mut g, w_dl).timed_out());
        }
    }

    // Commit a new file (`c_post.bin`, 500 bytes, 8192 alloc) into subtree 102!
    let edit = vec![UsnDeltaV3 {
        fixed: UsnDeltaFixedV3 {
            usn: 50,
            file_reference_number: 203,
            parent_file_reference_number: 102,
            reason: K_USN_REASON_FILE_CREATE | K_USN_REASON_DATA_EXTEND,
            timestamp: 50,
            creation_time: 50,
            last_modified_time: 50,
            last_access_time: 50,
            size_bytes: 500,
            allocated_size_bytes: 8192,
            file_attributes: K_FILE_ATTRIBUTE_ARCHIVE,
            field_mask: K_USN_FIELD_MASK_ALL | K_USN_FIELD_ALLOCATED_SIZE_BYTES,
            file_name_length_chars: 10,
        },
        file_name: to_u16("c_post.bin"),
    }];
    assert!(pipeline.apply_usn_batch_v3(vol_id, &edit));

    let direct_post = pipeline
        .get_folder_aggregate_until(vol_id, FileId::from_ntfs(100), &|| false)
        .0
        .expect("direct post");
    assert_eq!(direct_post.item_count, direct_pre.item_count + 1);
    assert_eq!(
        direct_post.total_size_bytes,
        direct_pre.total_size_bytes + 500
    );

    // c3 submits AFTER the commit while c2's pre-commit read is STILL suspended!
    send_agg(&c3, 11, 100);
    let c3_reply = read_agg(&c3, 11, Duration::from_secs(4)).expect("c3 post-commit reply");

    // Release c2's pre-commit traversal.
    {
        *y2_release.0.lock() = true;
        y2_release.1.notify_all();
    }
    pipeline.set_aggregate_batch_hook_for_testing(None);
    let _ = read_agg(&c2, 10, Duration::from_secs(4)).expect("c2 pre-commit reply");

    assert_eq!(c3_reply.status, FolderAggregateStatus::Resolved);
    assert_eq!(
        c3_reply.item_count, direct_post.item_count,
        "Y2 violation: post-commit subscriber inherited stale pre-commit item_count!"
    );
    assert_eq!(
        c3_reply.total_size_bytes, direct_post.total_size_bytes,
        "Y2 violation: post-commit subscriber inherited stale pre-commit total_size_bytes!"
    );
    assert_eq!(
        c3_reply.total_allocated_size_bytes,
        direct_post.total_allocated_size_bytes
    );

    let diag = harness.server.aggregate_waiter_diagnostics_for_testing();
    assert_eq!(diag.total_waiters, 0);

    drop(c3);
    drop(c2);
}

/// Y3 server side: hot paused key bounds waiters per client, per key, and globally,
/// rejects excess explicitly, lets a draining second client on an unrelated folder progress
/// immediately, delivers 1 result each ONLY to live accepted waiters after disconnects,
/// and drains all waiter counts to zero.
#[test]
fn y3_hot_key_bounds_waiters_preserves_independent_client_and_drains_on_recovery() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("y3_hot.db");
    let pipeline = Arc::new(IndexPipeline::new());
    assert!(pipeline.open(&db_path.to_string_lossy(), None));

    let vol_key = VolumeKey::new([0x73; 16], 0x7373_0001);
    let vol_id = pipeline.resolve_volume(&vol_key);
    assert!(pipeline.set_volume_available(vol_id, true, 1));

    // Folder A (frn=100, paused hot key) and Folder B (frn=200, independent fast folder).
    let mut records = vec![
        make_mft_v2(5, 5, "Y:", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
        make_mft_v2(100, 5, "HotA", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
        make_mft_v2(200, 5, "FastB", 0, 0, K_FILE_ATTRIBUTE_DIRECTORY),
        make_mft_v2(201, 200, "b1.bin", 1234, 4096, K_FILE_ATTRIBUTE_ARCHIVE),
        make_mft_v2(202, 200, "b2.bin", 2345, 4096, K_FILE_ATTRIBUTE_ARCHIVE),
    ];
    for d in 0..80u64 {
        records.push(make_mft_v2(
            1000 + d,
            100,
            &format!("hot_sub_{d}"),
            0,
            0,
            K_FILE_ATTRIBUTE_DIRECTORY,
        ));
    }
    records.push(make_mft_v2(
        2001,
        1000,
        "a1.bin",
        9000,
        12288,
        K_FILE_ATTRIBUTE_ARCHIVE,
    ));
    assert!(pipeline.apply_mft_batch_v2(vol_id, &records));

    let direct_a = pipeline
        .get_folder_aggregate_until(vol_id, FileId::from_ntfs(100), &|| false)
        .0
        .expect("direct A");
    let direct_b = pipeline
        .get_folder_aggregate_until(vol_id, FileId::from_ntfs(200), &|| false)
        .0
        .expect("direct B");

    let harness = UiHarness::start("y3_hot", Arc::clone(&pipeline));
    let dl = Instant::now() + Duration::from_secs(15);

    let pause_entered = Arc::new((parking_lot::Mutex::new(false), parking_lot::Condvar::new()));
    let pause_release = Arc::new((parking_lot::Mutex::new(false), parking_lot::Condvar::new()));
    let _g_p = ZReleaseGuard(Arc::clone(&pause_release));
    {
        let ent = Arc::clone(&pause_entered);
        let rel = Arc::clone(&pause_release);
        let fired = Arc::new(AtomicBool::new(false));
        pipeline.set_aggregate_batch_hook_for_testing(Some(Arc::new(move |vid, frn, _batch| {
            if vid == vol_id && frn == FileId::from_ntfs(100) && !fired.swap(true, Ordering::AcqRel)
            {
                *ent.0.lock() = true;
                ent.1.notify_all();
                let mut g = rel.0.lock();
                while !*g {
                    rel.1.wait(&mut g);
                }
            }
        })));
    }

    let c_flood = connect_pipe_client(&harness.pipe_name);
    let c_drop = connect_pipe_client(&harness.pipe_name);
    let c_other = connect_pipe_client(&harness.pipe_name);
    for c in [&c_flood, &c_drop, &c_other] {
        assert!(PipeFraming::write_frame_overlapped(
            c,
            UiMessageType::Subscribe.to_u16(),
            &[],
            None,
            Some(dl),
        ));
        let _ = read_ui_frame_timeout(c, Duration::from_secs(2)).expect("SubscribeAck");
    }

    let send_agg = |cli: &OwnedHandle, req_id: u64, frn: u64| {
        let p = RequestFolderAggregatePayload {
            request_id: req_id,
            volume_row_id: vol_id.0,
            parent_frn_low: frn,
            parent_frn_high: 0,
        };
        assert!(PipeFraming::write_frame_overlapped(
            cli,
            UiMessageType::RequestFolderAggregate.to_u16(),
            &p.to_le_bytes(),
            None,
            Some(dl),
        ));
    };

    // Start hot key A traversal and pause it.
    send_agg(&c_flood, 1, 100);
    {
        let w_dl = Instant::now() + Duration::from_secs(5);
        let mut g = pause_entered.0.lock();
        while !*g {
            assert!(!pause_entered.1.wait_until(&mut g, w_dl).timed_out());
        }
    }

    // Flood 40 duplicate requests on `c_flood` (draining replies as they arrive so L1 pipe never stalls)
    // and 4 requests on `c_drop` (which will disconnect before A completes).
    let mut flood_incomplete = 0usize;
    let mut flood_resolved = 0usize;
    let mut flood_seen_ids = HashSet::new();
    for req_id in 2..=40u64 {
        send_agg(&c_flood, req_id, 100);
    }
    for req_id in 101..=104u64 {
        send_agg(&c_drop, req_id, 100);
    }

    // Drain immediate explicit rejections (`Incomplete`) on `c_flood` while A is STILL paused!
    let reject_dl = Instant::now() + Duration::from_secs(3);
    while flood_incomplete < 24 && Instant::now() < reject_dl {
        if let Some(f) = read_ui_frame_timeout(&c_flood, Duration::from_millis(150))
            && f.header.message_type == UiMessageType::FolderAggregateResultV2.to_u16()
        {
            let dec = FolderAggregateResultV2Payload::decode(&f.payload).unwrap();
            assert!(
                flood_seen_ids.insert(dec.request_id),
                "duplicate reply for request_id {}",
                dec.request_id
            );
            assert_eq!(dec.status, FolderAggregateStatus::Incomplete);
            flood_incomplete += 1;
        }
    }
    let diag_paused = harness.server.aggregate_waiter_diagnostics_for_testing();
    assert!(
        diag_paused.peak_client_waiters <= 16,
        "Y3 violation: per-client waiters {} exceeded cap 16!",
        diag_paused.peak_client_waiters
    );
    assert!(
        diag_paused.peak_total_waiters <= 32,
        "Y3 violation: hot-key total waiters {} exceeded cap 32!",
        diag_paused.peak_total_waiters
    );
    assert_eq!(
        flood_incomplete, 24,
        "Y3 violation: expected 24 explicit Incomplete rejections for 40 requests (cap 16), got {flood_incomplete}"
    );

    // While hot key A is STILL paused and overloaded, `c_other` requests unrelated folder B ->
    // MUST complete promptly with exact totals!
    let t_other = Instant::now();
    send_agg(&c_other, 500, 200);
    let mut got_b = None;
    let b_dl = Instant::now() + Duration::from_secs(3);
    while got_b.is_none() && Instant::now() < b_dl {
        if let Some(f) = read_ui_frame_timeout(&c_other, Duration::from_millis(200))
            && f.header.message_type == UiMessageType::FolderAggregateResultV2.to_u16()
        {
            let dec = FolderAggregateResultV2Payload::decode(&f.payload).unwrap();
            if dec.request_id == 500 {
                got_b = Some(dec);
            }
        }
    }
    let b_res = got_b.expect("unrelated folder B must complete while hot key A is paused");
    assert_eq!(b_res.status, FolderAggregateStatus::Resolved);
    assert_eq!(b_res.item_count, direct_b.item_count);
    assert_eq!(b_res.total_size_bytes, direct_b.total_size_bytes);
    assert!(
        t_other.elapsed() < Duration::from_secs(2),
        "unrelated client B stalled behind hot key A: {:?}",
        t_other.elapsed()
    );

    // Disconnect `c_drop` BEFORE releasing A -> only live accepted waiters on `c_flood` settle!
    drop(c_drop);
    let wait_drop = Instant::now() + Duration::from_secs(3);
    while harness.server.active_client_count() > 2 && Instant::now() < wait_drop {
        thread::sleep(Duration::from_millis(10));
    }

    // Release hot key A -> `c_flood`'s 16 accepted waiters receive 1 Resolved result each!
    {
        *pause_release.0.lock() = true;
        pause_release.1.notify_all();
    }
    pipeline.set_aggregate_batch_hook_for_testing(None);

    let res_dl = Instant::now() + Duration::from_secs(4);
    while flood_resolved < 16 && Instant::now() < res_dl {
        if let Some(f) = read_ui_frame_timeout(&c_flood, Duration::from_millis(200))
            && f.header.message_type == UiMessageType::FolderAggregateResultV2.to_u16()
        {
            let dec = FolderAggregateResultV2Payload::decode(&f.payload).unwrap();
            assert!(
                flood_seen_ids.insert(dec.request_id),
                "duplicate reply for request_id {}",
                dec.request_id
            );
            assert_eq!(dec.status, FolderAggregateStatus::Resolved);
            assert_eq!(dec.item_count, direct_a.item_count);
            assert_eq!(dec.total_size_bytes, direct_a.total_size_bytes);
            assert_eq!(
                dec.total_allocated_size_bytes,
                direct_a.total_allocated_size_bytes
            );
            flood_resolved += 1;
        }
    }
    assert_eq!(flood_resolved, 16);
    assert_eq!(flood_seen_ids.len(), 40);

    // All retained demand MUST drain to 0!
    let diag_final = harness.server.aggregate_waiter_diagnostics_for_testing();
    assert_eq!(diag_final.total_waiters, 0);

    drop(c_other);
    drop(c_flood);
}

// --- P5-P8: publication of requested directories ---

/// Long enough that only a missing outcome reaches it.
const K_PUBLICATION_WATCHDOG: Duration = Duration::from_secs(10);
/// Fits one of the test directories plus the drive listings, but never two of them.
const K_TIGHT_PAYLOAD_BYTES: usize = 3_000;

#[derive(Debug, PartialEq, Eq)]
enum DirectoryOutcome {
    Visible,
    Error(ff_protocol::ui_protocol::DirectoryErrorReason),
}

struct PublicationClient {
    pipe: OwnedHandle,
    section_prefix: String,
}

impl PublicationClient {
    fn connect(harness: &UiHarness) -> Self {
        let pipe = connect_pipe_client(&harness.pipe_name);
        assert!(PipeFraming::write_frame_overlapped(
            &pipe,
            UiMessageType::Subscribe.to_u16(),
            &[],
            None,
            Some(Instant::now() + K_PUBLICATION_WATCHDOG),
        ));
        let ack = read_ui_frame_timeout(&pipe, Duration::from_secs(3)).expect("SubscribeAck");
        let ack = SubscribeAckPayload::decode(&ack.payload).expect("decode SubscribeAck");
        Self {
            pipe,
            section_prefix: String::from_utf16_lossy(&ack.section_name),
        }
    }

    fn request(&self, path: &[u16]) {
        assert!(PipeFraming::write_frame_overlapped(
            &self.pipe,
            UiMessageType::RequestDirectory.to_u16(),
            &RequestDirectoryPayload {
                path: path.to_vec(),
            }
            .encode()
            .unwrap(),
            None,
            Some(Instant::now() + K_PUBLICATION_WATCHDOG),
        ));
    }

    /// The entry count of `path` in the current mapping, as a client reads it.
    fn visible_entries(&self, harness: &UiHarness, path: &[u16]) -> Option<usize> {
        let generation = harness.snapshot_publisher.current_generation();
        read_mapped_snapshot_section(&format!("{}.{generation}", self.section_prefix), generation)?
            .iter()
            .find(|(p, d)| {
                ff_protocol::windows_path::windows_path_equal_u16(p, path)
                    && d.status == ff_protocol::snapshot_format::DirectoryEnumerationStatus::Success
            })
            .map(|(_, d)| d.entries.len())
    }

    /// Waits until `path` is readable or an error names it.
    fn outcome(&self, harness: &UiHarness, path: &[u16]) -> Option<DirectoryOutcome> {
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if let Some(reason) = self.next_error_for(path, Duration::from_millis(20)) {
                return Some(DirectoryOutcome::Error(reason));
            }
            if self.visible_entries(harness, path).is_some() {
                return Some(DirectoryOutcome::Visible);
            }
        }
        None
    }

    fn next_error_for(
        &self,
        path: &[u16],
        timeout: Duration,
    ) -> Option<ff_protocol::ui_protocol::DirectoryErrorReason> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(frame) = read_ui_frame_timeout(&self.pipe, timeout)
                && frame.header.message_type == UiMessageType::DirectoryError.to_u16()
                && let Some(err) =
                    ff_protocol::ui_protocol::DirectoryErrorPayload::decode(&frame.payload)
                && ff_protocol::windows_path::windows_path_equal_u16(&err.path, path)
            {
                return Some(err.reason);
            }
        }
        None
    }
}

struct PublicationFixture {
    tmp: TempDir,
    pipeline: Arc<IndexPipeline>,
    volume: VolumeRowId,
    harness: UiHarness,
}

impl PublicationFixture {
    /// One indexed volume supplies optional warmup rows next to the requested real directories.
    fn new(tag: &str) -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let pipeline = Arc::new(IndexPipeline::new());
        assert!(pipeline.open(&tmp.path().join("p.db").to_string_lossy(), None));
        let volume = pipeline.resolve_volume(&VolumeKey {
            volume_guid: [0xB5; 16],
            serial_number: 0x5050,
        });
        assert!(pipeline.set_volume_available(volume, true, 1));
        pipeline.set_volume_rules(
            volume,
            VolumeSetting {
                key: "V:\\".to_owned(),
                enabled: true,
                rules: Vec::new(),
            },
        );
        let mut records = vec![make_mft_v2(5, 5, "V:", 0, 0, 0x10)];
        for d in 0..8u64 {
            records.push(make_mft_v2(100 + d, 5, &format!("Warm_{d}"), 0, 0, 0x10));
        }
        assert!(pipeline.apply_mft_batch_v2(volume, &records));
        let harness = UiHarness::start(tag, Arc::clone(&pipeline));
        harness
            .server
            .set_publish_budgets_for_testing(64, K_TIGHT_PAYLOAD_BYTES);
        Self {
            tmp,
            pipeline,
            volume,
            harness,
        }
    }

    fn dir(&self, name: &str, files: usize) -> Vec<u16> {
        let dir = self.tmp.path().join(name);
        fs::create_dir_all(&dir).expect("dir");
        for i in 0..files {
            fs::write(dir.join(format!("{name}_file_{i:03}.txt")), b"x").expect("file");
        }
        to_u16(&dir.to_string_lossy())
    }

    /// Changes the index so that the next publish has something new to export.
    fn touch_index(&self, frn: u64) {
        assert!(self.pipeline.apply_mft_batch_v2(
            self.volume,
            &[make_mft_v2(frn, 5, &format!("Late_{frn}"), 0, 0, 0x10)]
        ));
    }

    fn wait_for_publish_calls(&self, calls: u64) {
        let deadline = Instant::now() + K_PUBLICATION_WATCHDOG;
        while self
            .harness
            .server
            .publish_stats_for_testing()
            .publish_calls
            < calls
        {
            assert!(Instant::now() < deadline, "request never reached publish");
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn publish_calls(&self) -> u64 {
        self.harness
            .server
            .publish_stats_for_testing()
            .publish_calls
    }

    /// Runs `at_gate` once, on the publishing thread, when it reaches `point`.
    fn at_publish_gate(
        &self,
        point: ff_engine::ui_server::UiServerPublishHookPoint,
        at_gate: impl Fn() + Send + Sync + 'static,
    ) -> Arc<AtomicBool> {
        let fired = Arc::new(AtomicBool::new(false));
        let hook_fired = Arc::clone(&fired);
        self.harness
            .server
            .set_publish_hook_for_testing(Some(Arc::new(move |reached, _| {
                if reached == point && !hook_fired.swap(true, Ordering::AcqRel) {
                    at_gate();
                }
            })));
        fired
    }

    /// Holds the first publisher at `point` until the returned sender fires.
    fn hold_publisher(
        &self,
        point: ff_engine::ui_server::UiServerPublishHookPoint,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let gate = parking_lot::Mutex::new((held_tx, release_rx));
        self.at_publish_gate(point, move || {
            let gate = gate.lock();
            gate.0.send(()).expect("test is waiting");
            gate.1
                .recv_timeout(K_PUBLICATION_WATCHDOG)
                .expect("test must release the publisher");
        });
        (held_rx, release_tx)
    }
}

/// Ignored by `outcome` checks: proves that nothing keeps publishing once demand stops.
fn assert_publication_settles(fx: &PublicationFixture) {
    let deadline = Instant::now() + K_PUBLICATION_WATCHDOG;
    loop {
        let before = fx.harness.server.publish_stats_for_testing();
        thread::sleep(Duration::from_millis(150));
        if fx.harness.server.publish_stats_for_testing() == before {
            return;
        }
        assert!(Instant::now() < deadline, "publication never settles");
    }
}

#[test]
fn p5_unchanged_request_is_served_after_displacement() {
    let fx = PublicationFixture::new("p5");
    let (a, b) = (fx.dir("a", 25), fx.dir("b", 25));
    let client = PublicationClient::connect(&fx.harness);
    let start = fx.harness.server.publish_stats_for_testing();
    for round in 0..4 {
        for (shown, hidden) in [(&a, &b), (&b, &a)] {
            client.request(shown);
            assert_eq!(
                client.outcome(&fx.harness, shown),
                Some(DirectoryOutcome::Visible),
                "round {round}"
            );
            assert_eq!(client.visible_entries(&fx.harness, hidden), None);
        }
    }
    assert_publication_settles(&fx);
    let stats = fx.harness.server.publish_stats_for_testing();
    assert!(stats.last_encoded_bytes <= K_TIGHT_PAYLOAD_BYTES);
    println!(
        "BENCH_METRIC track=P5 name=alternating_requests requests=8 generations={} volume_exports={} encoded_bytes={} budget_bytes={K_TIGHT_PAYLOAD_BYTES}",
        stats.committed_generations - start.committed_generations,
        stats.volume_export_calls - start.volume_export_calls,
        stats.last_encoded_bytes,
    );
    assert_eq!(
        stats.committed_generations - start.committed_generations,
        8,
        "one generation per displaced request"
    );

    // `b` is visible, so asking for it again is free.
    let calls = fx.publish_calls();
    for _ in 0..30 {
        client.request(&b);
    }
    fx.wait_for_publish_calls(calls + 1);
    assert_publication_settles(&fx);
    let after = fx.harness.server.publish_stats_for_testing();
    assert_eq!(after.committed_generations, stats.committed_generations);
    assert_eq!(after.volume_export_calls, stats.volume_export_calls);

    // A client that reconnects gets the displaced directory as well.
    drop(client);
    let client = PublicationClient::connect(&fx.harness);
    client.request(&a);
    assert_eq!(
        client.outcome(&fx.harness, &a),
        Some(DirectoryOutcome::Visible)
    );
}

#[test]
fn p5_competing_clients_each_get_an_outcome() {
    use ff_engine::ui_server::UiServerPublishHookPoint;
    let fx = PublicationFixture::new("p5c");
    let (a, b) = (fx.dir("a", 25), fx.dir("b", 25));
    let first = PublicationClient::connect(&fx.harness);
    let second = PublicationClient::connect(&fx.harness);
    let (held, release) = fx.hold_publisher(UiServerPublishHookPoint::AfterExportBeforeCommit);
    fx.touch_index(900);
    let server = Arc::clone(&fx.harness.server);
    let publisher = thread::spawn(move || server.publish_snapshot());
    held.recv_timeout(K_PUBLICATION_WATCHDOG).expect("held");
    let calls = fx.publish_calls();
    first.request(&a);
    second.request(&b);
    fx.wait_for_publish_calls(calls + 2);
    release.send(()).expect("publisher is waiting");
    publisher.join().expect("publisher");

    let outcomes = [
        first.outcome(&fx.harness, &a),
        second.outcome(&fx.harness, &b),
    ];
    assert!(
        outcomes.contains(&Some(DirectoryOutcome::Visible)),
        "{outcomes:?}"
    );
    assert!(
        outcomes.iter().all(Option::is_some),
        "a request that does not fit must not stay silent: {outcomes:?}"
    );
    assert_publication_settles(&fx);
}

#[test]
fn p6_insertion_during_oversize_accounting_is_delivered() {
    use ff_engine::ui_server::UiServerPublishHookPoint;
    let fx = PublicationFixture::new("p6i");
    let (big, small) = (fx.dir("big", 200), fx.dir("small", 5));
    let first = PublicationClient::connect(&fx.harness);
    let second = PublicationClient::connect(&fx.harness);
    let (held, release) = fx.hold_publisher(UiServerPublishHookPoint::BeforeOversizeAccounting);
    first.request(&big);
    held.recv_timeout(K_PUBLICATION_WATCHDOG).expect("held");
    let calls = fx.publish_calls();
    second.request(&small);
    fx.wait_for_publish_calls(calls + 1);
    release.send(()).expect("publisher is waiting");

    assert_eq!(
        second.outcome(&fx.harness, &small),
        Some(DirectoryOutcome::Visible),
        "a generation that never contained the insertion was credited with it"
    );
    assert!(matches!(
        first.outcome(&fx.harness, &big),
        Some(DirectoryOutcome::Error(_))
    ));
}

#[test]
fn p6_replaced_oversized_directory_gets_no_stale_error() {
    use ff_engine::ui_server::UiServerPublishHookPoint;
    let fx = PublicationFixture::new("p6r");
    let big = fx.dir("big", 200);
    let client = PublicationClient::connect(&fx.harness);
    let (held, release) = fx.hold_publisher(UiServerPublishHookPoint::BeforeOversizeAccounting);
    client.request(&big);
    held.recv_timeout(K_PUBLICATION_WATCHDOG).expect("held");
    for i in 5..200 {
        fs::remove_file(
            fx.tmp
                .path()
                .join("big")
                .join(format!("big_file_{i:03}.txt")),
        )
        .expect("remove");
    }
    // The watcher may report a half-deleted listing that is still too large. Let it finish or block
    // behind the held publisher, so that the next publish call belongs to the request below.
    let mut calls = fx.publish_calls();
    loop {
        thread::sleep(Duration::from_millis(400));
        let now = fx.publish_calls();
        if now == calls {
            break;
        }
        calls = now;
    }
    client.request(&big);
    fx.wait_for_publish_calls(calls + 1);
    release.send(()).expect("publisher is waiting");

    assert_eq!(
        client.next_error_for(&big, Duration::from_millis(700)),
        None
    );
    assert_eq!(client.visible_entries(&fx.harness, &big), Some(5));
}

#[test]
fn p7_request_at_the_final_gate_is_serviced() {
    use ff_engine::ui_server::UiServerPublishHookPoint;
    let fx = PublicationFixture::new("p7");
    let late = fx.dir("late", 5);
    let client = PublicationClient::connect(&fx.harness);
    let (held, release) = fx.hold_publisher(UiServerPublishHookPoint::BeforePublisherRetire);
    fx.touch_index(900);
    let server = Arc::clone(&fx.harness.server);
    let publisher = thread::spawn(move || server.publish_snapshot());
    held.recv_timeout(K_PUBLICATION_WATCHDOG).expect("held");
    let calls = fx.publish_calls();
    client.request(&late);
    fx.wait_for_publish_calls(calls + 1);
    release.send(()).expect("publisher is waiting");
    publisher.join().expect("publisher");
    assert_eq!(
        client.outcome(&fx.harness, &late),
        Some(DirectoryOutcome::Visible),
        "no publisher was left for the last request"
    );
}

#[test]
fn p7_waiter_takes_over_from_a_panicking_publisher() {
    use ff_engine::ui_server::UiServerPublishHookPoint;
    let fx = PublicationFixture::new("p7p");
    let late = fx.dir("late", 5);
    let client = PublicationClient::connect(&fx.harness);
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let gate = parking_lot::Mutex::new((held_tx, release_rx));
    fx.at_publish_gate(
        UiServerPublishHookPoint::AfterExportBeforeCommit,
        move || {
            let gate = gate.lock();
            gate.0.send(()).expect("test is waiting");
            let _ = gate.1.recv_timeout(K_PUBLICATION_WATCHDOG);
            panic!("injected publisher panic");
        },
    );
    fx.touch_index(900);
    let server = Arc::clone(&fx.harness.server);
    let publisher = thread::spawn(move || server.publish_snapshot());
    held_rx.recv_timeout(K_PUBLICATION_WATCHDOG).expect("held");
    let calls = fx.publish_calls();
    client.request(&late);
    fx.wait_for_publish_calls(calls + 1);
    release_tx.send(()).expect("publisher is waiting");
    assert!(publisher.join().is_err(), "the panic was injected");
    assert_eq!(
        client.outcome(&fx.harness, &late),
        Some(DirectoryOutcome::Visible)
    );
}

/// The index takes over a watched folder while that folder's watch waits for the publisher.
#[test]
fn p7_promotion_does_not_wait_for_a_watch_that_waits_to_publish() {
    use ff_engine::ui_server::UiServerPublishHookPoint;
    let fx = PublicationFixture::new("p7w");
    let watched = fx.dir("watched", 2);
    let client = PublicationClient::connect(&fx.harness);
    client.request(&watched);
    assert_eq!(
        client.outcome(&fx.harness, &watched),
        Some(DirectoryOutcome::Visible)
    );
    let deadline = Instant::now() + K_PUBLICATION_WATCHDOG;
    while !fx.harness.server.is_path_watched_for_testing(&watched) {
        assert!(Instant::now() < deadline, "the folder is never watched");
        thread::sleep(Duration::from_millis(5));
    }
    assert_publication_settles(&fx);

    let (held, release) = fx.hold_publisher(UiServerPublishHookPoint::AfterExportBeforeCommit);
    fx.touch_index(900);
    let server = Arc::clone(&fx.harness.server);
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        server.publish_snapshot();
        let _ = done_tx.send(());
    });
    held.recv_timeout(K_PUBLICATION_WATCHDOG).expect("held");
    let calls = fx.publish_calls();
    let path = String::from_utf16(&watched).expect("path");
    fs::write(std::path::Path::new(&path).join("new.txt"), b"x").expect("new file");
    fx.wait_for_publish_calls(calls + 1);

    // The index now covers the folder, so the next pass takes it over.
    let drive = path.chars().next().expect("drive").to_ascii_uppercase();
    let key = resolve_volume_key_for_drive_letter(drive as u16).expect("volume key");
    let volume = fx.pipeline.resolve_volume(&key);
    assert!(fx.pipeline.set_volume_available(volume, true, 1));
    fx.pipeline.set_volume_rules(
        volume,
        VolumeSetting {
            key: format!("{drive}:\\"),
            enabled: true,
            rules: Vec::new(),
        },
    );
    let mut records = vec![make_mft_v2(5, 5, &format!("{drive}:"), 0, 0, 0x10)];
    let mut parent = 5u64;
    for (frn, name) in (5000u64..).zip(path[2..].split('\\').filter(|s| !s.is_empty())) {
        records.push(make_mft_v2(frn, parent, name, 0, 0, 0x10));
        parent = frn;
    }
    assert!(fx.pipeline.apply_mft_batch_v2(volume, &records));
    fx.harness.server.assume_index_current_for_testing();
    release.send(()).expect("publisher is waiting");

    if done_rx.recv_timeout(K_PUBLICATION_WATCHDOG).is_err() {
        // Dropping the fixture would wait for the stuck threads.
        std::mem::forget(fx);
        panic!("the publisher and the watch wait for each other");
    }
    assert!(!fx.harness.server.is_path_watched_for_testing(&watched));
}

#[test]
fn p8_failed_publication_answers_every_waiting_request() {
    use ff_engine::ui_server::UiServerPublishHookPoint;
    use ff_protocol::ui_protocol::DirectoryErrorReason;
    let fx = PublicationFixture::new("p8");
    let (a, b) = (fx.dir("a", 4), fx.dir("b", 4));
    let first = PublicationClient::connect(&fx.harness);
    let second = PublicationClient::connect(&fx.harness);
    let bystander = PublicationClient::connect(&fx.harness);
    let (held, release) = fx.hold_publisher(UiServerPublishHookPoint::AfterExportBeforeCommit);
    fx.touch_index(900);
    let server = Arc::clone(&fx.harness.server);
    let publisher = thread::spawn(move || server.publish_snapshot());
    held.recv_timeout(K_PUBLICATION_WATCHDOG).expect("held");
    let calls = fx.publish_calls();
    first.request(&a);
    second.request(&b);
    fx.wait_for_publish_calls(calls + 2);
    // Both the combined attempt and the one without warmup rows fail.
    fx.harness.server.set_publish_failure_for_testing(true);
    release.send(()).expect("publisher is waiting");
    publisher.join().expect("publisher");

    let failed = Some(DirectoryOutcome::Error(DirectoryErrorReason::PublishFailed));
    assert_eq!(first.outcome(&fx.harness, &a), failed);
    assert_eq!(second.outcome(&fx.harness, &b), failed);
    for path in [&a, &b] {
        assert_eq!(
            bystander.next_error_for(path, Duration::from_millis(200)),
            None,
            "a client that asked for nothing must not be failed"
        );
    }

    fx.harness.server.set_publish_failure_for_testing(false);
    first.request(&a);
    assert_eq!(
        first.outcome(&fx.harness, &a),
        Some(DirectoryOutcome::Visible),
        "a retry recovers"
    );
}

#[test]
fn p8_retry_exhaustion_still_delivers_the_last_state() {
    use ff_engine::ui_server::UiServerPublishHookPoint;
    let fx = PublicationFixture::new("p8r");
    let wanted = fx.dir("wanted", 5);
    let client = PublicationClient::connect(&fx.harness);
    // More changes than the publisher tolerates before it commits a superseded build.
    let (pipeline, volume) = (Arc::clone(&fx.pipeline), fx.volume);
    let passes = Arc::new(AtomicU64::new(0));
    let hook_passes = Arc::clone(&passes);
    fx.harness
        .server
        .set_publish_hook_for_testing(Some(Arc::new(move |point, _| {
            if point == UiServerPublishHookPoint::AfterExportBeforeCommit {
                let pass = hook_passes.fetch_add(1, Ordering::AcqRel);
                if pass < 9 {
                    assert!(pipeline.apply_mft_batch_v2(
                        volume,
                        &[make_mft_v2(
                            900 + pass,
                            5,
                            &format!("Burst_{pass}"),
                            0,
                            0,
                            0x10
                        )]
                    ));
                }
            }
        })));
    client.request(&wanted);
    assert_eq!(
        client.outcome(&fx.harness, &wanted),
        Some(DirectoryOutcome::Visible)
    );
    assert_publication_settles(&fx);
    assert!(passes.load(Ordering::Acquire) >= 10);
    assert_eq!(
        client.visible_entries(&fx.harness, &to_u16("V:\\")),
        Some(8 + 9),
        "the final generation holds the whole burst"
    );
    let committed = fx
        .harness
        .server
        .publish_stats_for_testing()
        .committed_generations;
    fx.harness.server.publish_snapshot();
    assert_eq!(
        fx.harness
            .server
            .publish_stats_for_testing()
            .committed_generations,
        committed
    );
}

/// A change made after a folder is listed but before its watch runs must still reach clients.
#[test]
fn change_between_listing_and_watching_is_published() {
    use ff_engine::ui_server::UiServerDirectoryHookPoint;
    use ff_protocol::windows_path::windows_path_equal_u16;

    let tmp = TempDir::new().expect("tempdir");
    let dir = tmp.path().join("watched");
    fs::create_dir_all(&dir).expect("dir");
    fs::write(dir.join("before.txt"), b"1").expect("before");
    let dir_u16 = to_u16(&dir.to_string_lossy());

    let pipeline = Arc::new(IndexPipeline::new());
    assert!(pipeline.open(&tmp.path().join("gap.db").to_string_lossy(), None));
    let harness = UiHarness::start("watch_gap", Arc::clone(&pipeline));
    let client = connect_pipe_client(&harness.pipe_name);
    let deadline = Instant::now() + Duration::from_secs(10);
    let send = |kind: UiMessageType, payload: &[u8]| {
        assert!(PipeFraming::write_frame_overlapped(
            &client,
            kind.to_u16(),
            payload,
            None,
            Some(deadline),
        ));
    };
    send(UiMessageType::Subscribe, &[]);
    let ack_frame = read_ui_frame_timeout(&client, Duration::from_secs(2)).expect("SubscribeAck");
    let ack = SubscribeAckPayload::decode(&ack_frame.payload).expect("decode SubscribeAck");
    let prefix = String::from_utf16_lossy(&ack.section_name);

    let hooked_dir = dir.clone();
    let hooked_path = dir_u16.clone();
    harness
        .server
        .set_directory_hook_for_testing(Some(Arc::new(move |point, path| {
            if point == UiServerDirectoryHookPoint::AfterInsertBeforeWatchRegister
                && windows_path_equal_u16(path, &hooked_path)
            {
                fs::write(hooked_dir.join("in_the_gap.txt"), b"2").expect("gap file");
            }
        })));
    let request = RequestDirectoryPayload {
        path: dir_u16.clone(),
    };
    send(UiMessageType::RequestDirectory, &request.encode().unwrap());

    let listed = || {
        let g = harness.snapshot_publisher.current_generation();
        read_mapped_snapshot_section(&format!("{prefix}.{g}"), g).is_some_and(|snap| {
            snap.iter().any(|(p, d)| {
                windows_path_equal_u16(p, &dir_u16)
                    && d.entries
                        .iter()
                        .any(|e| String::from_utf16_lossy(&e.name) == "in_the_gap.txt")
            })
        })
    };
    while !listed() {
        assert!(
            Instant::now() < deadline,
            "a file created before the watch ran was never listed"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// A crawl fills the index in gradually and repeats only every few minutes, so what it recorded
/// must not stand in for the folder itself.
#[test]
fn crawled_index_never_stands_in_for_the_folder_on_disk() {
    use ff_engine::volume_identity::resolve_volume_key_for_drive_letter;
    use ff_protocol::settings::VolumeSetting;
    use ff_protocol::snapshot_format::DirectoryEnumerationStatus;
    use ff_protocol::windows_path::windows_path_equal_u16;

    const DIR_ATTR: u32 = 0x10;
    const FILE_ATTR: u32 = 0x20;

    let tmp = TempDir::new().expect("tempdir");
    let dir = tmp.path().join("crawled");
    fs::create_dir_all(dir.join("known")).expect("known");
    fs::write(dir.join("new.txt"), b"on disk").expect("new.txt");
    let dir_text = dir.to_string_lossy().into_owned();
    let dir_u16 = to_u16(&dir_text);

    let pipeline = Arc::new(IndexPipeline::new());
    assert!(pipeline.open(&tmp.path().join("crawl.db").to_string_lossy(), None));
    let drive = dir_text.chars().next().expect("drive").to_ascii_uppercase();
    let volume_key = resolve_volume_key_for_drive_letter(drive as u16).expect("volume key");
    let volume = pipeline.resolve_volume(&volume_key);
    assert!(pipeline.set_volume_available(volume, true, 1));
    pipeline.set_volume_rules(
        volume,
        VolumeSetting {
            key: format!("{drive}:\\"),
            enabled: true,
            rules: Vec::new(),
        },
    );
    let mut parent = 5u64;
    let mut records = vec![make_mft_v2(5, 5, &format!("{drive}:"), 0, 0, DIR_ATTR)];
    for (frn, segment) in (5000u64..).zip(dir_text[3..].split('\\')) {
        records.push(make_mft_v2(frn, parent, segment, 0, 0, DIR_ATTR));
        parent = frn;
    }
    // The crawl reached the folder, but not yet anything in it.
    assert!(pipeline.apply_mft_batch_v2(volume, &records));

    let harness = UiHarness::start("crawled", Arc::clone(&pipeline));
    harness.server.publish_snapshot();
    let client = connect_pipe_client(&harness.pipe_name);
    let deadline = Instant::now() + Duration::from_secs(10);
    let send = |kind: UiMessageType, payload: &[u8]| {
        assert!(PipeFraming::write_frame_overlapped(
            &client,
            kind.to_u16(),
            payload,
            None,
            Some(deadline),
        ));
    };
    send(UiMessageType::Subscribe, &[]);
    let ack_frame = read_ui_frame_timeout(&client, Duration::from_secs(2)).expect("SubscribeAck");
    let ack = SubscribeAckPayload::decode(&ack_frame.payload).expect("decode SubscribeAck");
    let prefix = String::from_utf16_lossy(&ack.section_name);

    // Names, sizes and index identities that clients can read, or `None` while unlisted.
    let listing = || {
        let g = harness.snapshot_publisher.current_generation();
        let snap = read_mapped_snapshot_section(&format!("{prefix}.{g}"), g)?;
        let (_, found) = snap
            .iter()
            .find(|(p, _)| windows_path_equal_u16(p, &dir_u16))?;
        assert_eq!(found.status, DirectoryEnumerationStatus::Success);
        let mut entries: Vec<(String, u64, u64)> = found
            .entries
            .iter()
            .map(|e| {
                (
                    String::from_utf16_lossy(&e.name),
                    e.size_bytes,
                    e.file_id_low,
                )
            })
            .collect();
        entries.sort();
        Some(entries)
    };
    let wait_for = |expected: &[(&str, u64, u64)]| {
        let expected: Vec<(String, u64, u64)> = expected
            .iter()
            .map(|&(name, size, id)| (name.to_owned(), size, id))
            .collect();
        loop {
            let now = listing();
            if now.as_ref() == Some(&expected) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{now:?} never became {expected:?}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    };

    assert_eq!(listing(), None, "an unrequested folder must not look empty");
    let request = RequestDirectoryPayload {
        path: dir_u16.clone(),
    };
    send(UiMessageType::RequestDirectory, &request.encode().unwrap());
    wait_for(&[("known", 0, 0), ("new.txt", 7, 0)]);

    // The crawl catches up, with one entry that has gone and one whose size has changed since.
    assert!(pipeline.apply_mft_batch_v2(
        volume,
        &[
            make_mft_v2(7001, parent, "known", 0, 0, DIR_ATTR),
            make_mft_v2(7002, parent, "new.txt", 999, 4096, FILE_ATTR),
            make_mft_v2(7003, parent, "deleted.txt", 1, 4096, FILE_ATTR),
        ],
    ));
    harness.server.publish_snapshot();
    wait_for(&[("known", 0, 7001), ("new.txt", 7, 7002)]);

    // The folder is still watched, so a change shows without another crawl.
    fs::write(dir.join("later.txt"), b"1").expect("later.txt");
    wait_for(&[
        ("known", 0, 7001),
        ("later.txt", 1, 0),
        ("new.txt", 7, 7002),
    ]);
}
