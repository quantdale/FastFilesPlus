//! Unprivileged background NTFS volume crawler (priority `%USERPROFILE%`,
//! shallow top-3 / 4096-dir quick pass, and 2-drive parallel deep BFS) that
//! seamlessly yields when the privileged service is active or indexing is paused.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::mem::offset_of;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ff_indexstore::identity::{FileId, VolumeKey, VolumeRowId};
use ff_protocol::records::{MftRecordFixedV2, MftRecordV2};
use ff_protocol::settings::{VolumeSetting, is_path_included, load_settings};
use parking_lot::{Condvar, Mutex};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, ERROR_PATH_NOT_FOUND, FILETIME,
    GetLastError, HANDLE, INVALID_HANDLE_VALUE, MAX_PATH,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_NO_RECALL,
    FILE_ID_EXTD_DIR_INFO, FILE_ID_INFO, FILE_LIST_DIRECTORY, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FileIdExtdDirectoryInfo, FileIdInfo, GetDriveTypeW,
    GetFileInformationByHandle, GetFileInformationByHandleEx, GetLogicalDrives, OPEN_EXISTING,
    QueryDosDeviceW,
};
use windows_sys::Win32::System::Environment::GetEnvironmentVariableW;
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};

use crate::index_pipeline::{IndexPipeline, scan_rules_text};
use crate::volume_identity::{
    resolve_volume_guid_for_drive_letter, resolve_volume_key_for_drive_letter,
};
use crate::volume_session_manager::VolumeSessionManager;
use crate::win32_util::{RawHandleGuard, extended_api_path_u16, to_wide_nul, wide_to_string};

mod folder_sync;

use folder_sync::{ChangedFolders, FileLocation};

const DRIVE_FIXED: u32 = 3;
const K_SHALLOW_PASS_MAX_DEPTH: usize = 3;
const K_SHALLOW_PASS_MAX_DIRS: usize = 4096;
const K_MAX_PARALLEL_DRIVES: usize = 2;
const K_BATCH_RECORD_LIMIT: usize = 4096;
const K_DIR_INFO_BUFFER_BYTES: usize = 64 * 1024;
const K_PUBLISH_CADENCE: Duration = Duration::from_millis(1500);
const K_PAUSE_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// How often a drive that could not be identified is looked at again during a pause.
const K_UNIDENTIFIED_DRIVE_INTERVAL: Duration = Duration::from_secs(10);
const K_COMPLETED_DRIVE_REFRESH_INTERVAL: Duration = Duration::from_secs(30 * 60);
const K_PARTIAL_DRIVE_REFRESH_INTERVAL: Duration = Duration::from_secs(15 * 60);
const K_RETRY_BASE_BACKOFF: Duration = Duration::from_secs(10);
const K_RETRY_MAX_BACKOFF: Duration = Duration::from_secs(5 * 60);
const K_SYNTHETIC_PARENT_BASE: u64 = 0x4000_0000_0000_0000;
const K_SYNTHETIC_HASH_MASK: u64 = 0x3FFF_FFFF_FFFF_FFFF;
const K_MAX_FALLBACK_IDS_PER_VOLUME: usize = 1_000_000;
const K_NTFS_DEFAULT_ROOT_FRN: u64 = 5;

#[repr(C, align(8))]
struct AlignedDirBuffer {
    bytes: [u8; K_DIR_INFO_BUFFER_BYTES],
}

/// Explicit outcome of a background volume crawl pass or drive scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrawlOutcome {
    /// Root and all included directories enumerated to normal end and every write succeeded.
    Complete,
    /// Root enumerated and all store writes succeeded, but some non-root children were
    /// inaccessible, failed a read, or lacked representable identities.
    Partial {
        inaccessible_children: usize,
        read_errors: usize,
        unresolved_identities: usize,
    },
    /// Yielded due to pause, stop, settings change, or privileged service takeover.
    Interrupted,
    /// Root open/read failed or a seed, batch, or completion persistence write failed.
    Failed {
        root_failed: bool,
        store_write_failed: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DriveScheduleState {
    Complete {
        next_due: Instant,
    },
    Partial {
        next_due: Instant,
    },
    RetryPending {
        consecutive_failures: u32,
        next_due: Instant,
    },
}

impl DriveScheduleState {
    fn is_due(&self, now: Instant) -> bool {
        match *self {
            Self::Complete { next_due }
            | Self::Partial { next_due }
            | Self::RetryPending { next_due, .. } => now >= next_due,
        }
    }
}

fn compute_retry_backoff(consecutive_failures: u32) -> Duration {
    let shift = consecutive_failures.saturating_sub(1).min(6);
    let secs = K_RETRY_BASE_BACKOFF
        .as_secs()
        .saturating_mul(1u64 << shift)
        .min(K_RETRY_MAX_BACKOFF.as_secs());
    Duration::from_secs(secs)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum FallbackIdKey {
    WideId([u8; 16]),
    NormalizedPath(Vec<u16>),
}

/// Collision-checked, deterministic per-volume fallback identity table shared across
/// profile, shallow, deep, and refresh traversals so entries with zero or 128-bit IDs
/// keep consistent IDs regardless of traversal order.
#[derive(Default)]
struct FallbackIdTable {
    key_to_id: HashMap<FallbackIdKey, u64>,
    id_to_key: HashMap<u64, FallbackIdKey>,
    max_entries: usize,
}

impl FallbackIdTable {
    fn new(max_entries: usize) -> Self {
        Self {
            key_to_id: HashMap::new(),
            id_to_key: HashMap::new(),
            max_entries,
        }
    }

    fn fnv1a_key(key: &FallbackIdKey) -> u64 {
        let mut h: u64 = 0xCBF2_9CE4_8422_2325;
        match key {
            FallbackIdKey::WideId(bytes) => {
                h ^= 0x57;
                h = h.wrapping_mul(0x0000_0100_0000_01B3);
                for &b in bytes {
                    h ^= u64::from(b);
                    h = h.wrapping_mul(0x0000_0100_0000_01B3);
                }
            }
            FallbackIdKey::NormalizedPath(path) => {
                h ^= 0x50;
                h = h.wrapping_mul(0x0000_0100_0000_01B3);
                for &u in path {
                    let lo = (u & 0xFF) as u8;
                    let hi = (u >> 8) as u8;
                    h ^= u64::from(lo);
                    h = h.wrapping_mul(0x0000_0100_0000_01B3);
                    h ^= u64::from(hi);
                    h = h.wrapping_mul(0x0000_0100_0000_01B3);
                }
            }
        }
        let masked = h & K_SYNTHETIC_HASH_MASK;
        K_SYNTHETIC_PARENT_BASE | if masked == 0 { 1 } else { masked }
    }

    fn resolve_or_assign(&mut self, key: FallbackIdKey) -> Option<u64> {
        if let Some(&existing) = self.key_to_id.get(&key) {
            return Some(existing);
        }
        if self.key_to_id.len() >= self.max_entries {
            return None;
        }
        let mut candidate = Self::fnv1a_key(&key);
        for _ in 0..4096 {
            match self.id_to_key.get(&candidate) {
                None => {
                    self.id_to_key.insert(candidate, key.clone());
                    self.key_to_id.insert(key, candidate);
                    return Some(candidate);
                }
                Some(existing_key) if existing_key == &key => return Some(candidate),
                Some(_) => {
                    let next_low =
                        (candidate & K_SYNTHETIC_HASH_MASK).wrapping_add(1) & K_SYNTHETIC_HASH_MASK;
                    candidate = K_SYNTHETIC_PARENT_BASE | if next_low == 0 { 1 } else { next_low };
                }
            }
        }
        None
    }
}

fn normalize_path_key_u16(parent: &[u16], child_name: &[u16]) -> Vec<u16> {
    let mut out = Vec::with_capacity(parent.len() + 1 + child_name.len());
    for &ch in parent {
        let mapped = if ch == b'/' as u16 {
            b'\\' as u16
        } else {
            ascii_upper_u16(ch)
        };
        out.push(mapped);
    }
    while out.len() > 3 && out.last() == Some(&(b'\\' as u16)) {
        out.pop();
    }
    if !out.ends_with(&[b'\\' as u16]) {
        out.push(b'\\' as u16);
    }
    for &ch in child_name {
        out.push(ascii_upper_u16(ch));
    }
    out
}

#[derive(Debug, Clone)]
struct CrawledDirEntry {
    file_id: [u8; 16],
    creation_time: u64,
    last_modified_time: u64,
    last_access_time: u64,
    size_bytes: u64,
    allocated_size_bytes: u64,
    attributes: u32,
    name_u16: Vec<u16>,
}

impl CrawledDirEntry {
    fn to_record(&self, file_ref: u64, parent_ref: u64) -> MftRecordV2 {
        MftRecordV2 {
            fixed: MftRecordFixedV2 {
                file_reference_number: file_ref,
                parent_file_reference_number: parent_ref,
                creation_time: self.creation_time,
                last_modified_time: self.last_modified_time,
                last_access_time: self.last_access_time,
                size_bytes: self.size_bytes,
                allocated_size_bytes: self.allocated_size_bytes,
                file_attributes: self.attributes,
                file_name_length_chars: u16::try_from(self.name_u16.len()).unwrap_or(u16::MAX),
            },
            file_name: self.name_u16.clone(),
        }
    }
}

fn join_path(dir: &[u16], name: &[u16]) -> Vec<u16> {
    let mut path = Vec::with_capacity(dir.len() + 1 + name.len());
    path.extend_from_slice(dir);
    if !path.ends_with(&[b'\\' as u16]) {
        path.push(b'\\' as u16);
    }
    path.extend_from_slice(name);
    path
}

fn split_file_id(id: [u8; 16]) -> (u64, u64) {
    let id = u128::from_le_bytes(id);
    (id as u64, (id >> 64) as u64)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirOpenError {
    AccessDenied,
    NotFound,
    Other(u32),
}

enum DirPageRead {
    Entries(Vec<CrawledDirEntry>),
    EndOfDirectory,
    ReadError,
    Malformed,
}

trait DirPageStream {
    fn next_page(&mut self) -> DirPageRead;
}

/// Turns a file's identity, folder and name into the ID its row is stored under.
type FileRefResolver<'a> = dyn Fn([u8; 16], &[u16], &[u16]) -> Option<u64> + 'a;
type OpenedDir = (Option<[u8; 16]>, Box<dyn DirPageStream>);

trait CrawlDirSource: Send + Sync {
    /// Opens a directory for listing, with the 128-bit identity of what was opened.
    fn open_dir(&self, path: &[u16]) -> Result<OpenedDir, DirOpenError>;
    fn query_dir_id(&self, path: &[u16]) -> Option<[u8; 16]>;
    /// Whether `drive_letter` still leads to the readable volume identified by `key`.
    fn volume_present(&self, drive_letter: u16, key: &VolumeKey) -> bool;
    /// Finds where file `id`, no longer listed in its folder, is now.
    fn locate_file(&self, drive_letter: u16, id: [u8; 16]) -> FileLocation;
}

struct Win32DirPageStream {
    handle: RawHandleGuard,
    dir_buffer: Box<AlignedDirBuffer>,
}

impl DirPageStream for Win32DirPageStream {
    fn next_page(&mut self) -> DirPageRead {
        // SAFETY: `dir_buffer.bytes` is 8-byte aligned writable memory of `K_DIR_INFO_BUFFER_BYTES`.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                self.handle.as_raw(),
                FileIdExtdDirectoryInfo,
                self.dir_buffer.bytes.as_mut_ptr().cast::<c_void>(),
                K_DIR_INFO_BUFFER_BYTES as u32,
            )
        };
        if ok == 0 {
            // SAFETY: Immediate Win32 error read after failed `GetFileInformationByHandleEx`.
            let err = unsafe { GetLastError() };
            return if err == ERROR_NO_MORE_FILES || err == ERROR_FILE_NOT_FOUND {
                DirPageRead::EndOfDirectory
            } else {
                DirPageRead::ReadError
            };
        }

        let min_record_bytes = offset_of!(FILE_ID_EXTD_DIR_INFO, FileName);
        let record_align = align_of::<FILE_ID_EXTD_DIR_INFO>();
        let mut entries = Vec::new();
        let mut offset = 0usize;
        loop {
            if offset > K_DIR_INFO_BUFFER_BYTES
                || K_DIR_INFO_BUFFER_BYTES - offset < min_record_bytes
            {
                return DirPageRead::Malformed;
            }
            // SAFETY: `offset` is bounded within `dir_buffer.bytes` and aligned to `record_align`.
            let info = unsafe {
                &*(self
                    .dir_buffer
                    .bytes
                    .as_ptr()
                    .add(offset)
                    .cast::<FILE_ID_EXTD_DIR_INFO>())
            };
            let remaining_bytes = K_DIR_INFO_BUFFER_BYTES - offset;
            let next_offset = info.NextEntryOffset as usize;
            let record_limit = if next_offset != 0 {
                if next_offset < min_record_bytes
                    || !next_offset.is_multiple_of(record_align)
                    || next_offset > remaining_bytes
                {
                    return DirPageRead::Malformed;
                }
                next_offset
            } else {
                remaining_bytes
            };

            let name_bytes = info.FileNameLength as usize;
            if name_bytes == 0
                || !name_bytes.is_multiple_of(2)
                || name_bytes > record_limit - min_record_bytes
            {
                return DirPageRead::Malformed;
            }
            let name_u16_len = name_bytes / 2;
            // SAFETY: `info.FileName` has `name_u16_len` UTF-16 code units inside `record_limit`.
            let name_slice =
                unsafe { std::slice::from_raw_parts(info.FileName.as_ptr(), name_u16_len) };

            if !is_dot_or_dotdot(name_slice) {
                entries.push(CrawledDirEntry {
                    file_id: info.FileId.Identifier,
                    creation_time: filetime_to_u64(FILETIME {
                        dwLowDateTime: info.CreationTime as u32,
                        dwHighDateTime: (info.CreationTime >> 32) as u32,
                    }),
                    last_modified_time: filetime_to_u64(FILETIME {
                        dwLowDateTime: info.LastWriteTime as u32,
                        dwHighDateTime: (info.LastWriteTime >> 32) as u32,
                    }),
                    last_access_time: filetime_to_u64(FILETIME {
                        dwLowDateTime: info.LastAccessTime as u32,
                        dwHighDateTime: (info.LastAccessTime >> 32) as u32,
                    }),
                    size_bytes: if info.EndOfFile > 0 {
                        info.EndOfFile as u64
                    } else {
                        0
                    },
                    allocated_size_bytes: if info.AllocationSize > 0 {
                        info.AllocationSize as u64
                    } else {
                        0
                    },
                    attributes: info.FileAttributes,
                    name_u16: name_slice.to_vec(),
                });
            }

            if next_offset == 0 {
                break;
            }
            offset += next_offset;
        }
        DirPageRead::Entries(entries)
    }
}

struct Win32CrawlDirSource;

impl CrawlDirSource for Win32CrawlDirSource {
    fn open_dir(&self, path: &[u16]) -> Result<OpenedDir, DirOpenError> {
        let mut ext_path = extended_api_path_u16(path);
        ext_path.push(0);
        // SAFETY: `ext_path` is NUL-terminated; opens directory metadata-only with no recall.
        let raw_handle = unsafe {
            CreateFileW(
                ext_path.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_NO_RECALL,
                ptr::null_mut(),
            )
        };
        if raw_handle == INVALID_HANDLE_VALUE {
            // SAFETY: Immediate Win32 error read.
            let err = unsafe { GetLastError() };
            return Err(match err {
                ERROR_ACCESS_DENIED => DirOpenError::AccessDenied,
                ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => DirOpenError::NotFound,
                other => DirOpenError::Other(other),
            });
        }
        let Some(handle) = RawHandleGuard::from_raw(raw_handle) else {
            return Err(DirOpenError::Other(0));
        };
        let handle_id = query_handle_file_id(handle.as_raw());
        let dir_buffer = Box::new(AlignedDirBuffer {
            bytes: [0u8; K_DIR_INFO_BUFFER_BYTES],
        });
        Ok((
            handle_id,
            Box::new(Win32DirPageStream { handle, dir_buffer }),
        ))
    }

    fn query_dir_id(&self, path: &[u16]) -> Option<[u8; 16]> {
        query_directory_file_id(path)
    }

    fn volume_present(&self, drive_letter: u16, key: &VolumeKey) -> bool {
        resolve_volume_key_for_drive_letter(drive_letter).as_ref() == Some(key)
    }

    fn locate_file(&self, drive_letter: u16, id: [u8; 16]) -> FileLocation {
        folder_sync::locate_file(drive_letter, id)
    }
}

fn drive_letter_bit(drive_letter: u16) -> u32 {
    let upper = ascii_upper_u16(drive_letter);
    if (b'A' as u16..=b'Z' as u16).contains(&upper) {
        1u32 << (upper - b'A' as u16)
    } else {
        0
    }
}

pub type SnapshotPublishCallback = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct CrawlerState {
    paused_drives: HashSet<u16>,
    settings_generation: u64,
    /// By volume: a letter can lead to another drive tomorrow.
    drive_schedules: HashMap<VolumeRowId, DriveScheduleState>,
    fallback_ids: HashMap<VolumeRowId, FallbackIdTable>,
    /// Drives the crawler indexes, by letter, with the settings generation they were found under.
    known_drives: HashMap<u16, (u64, DriveWork)>,
    last_publish: Option<Instant>,
}

#[derive(Clone)]
struct DriveWork {
    drive_letter: u16,
    volume_key: VolumeKey,
    volume_row_id: VolumeRowId,
    root_frn: u64,
    setting: VolumeSetting,
}

/// Unprivileged `FileIdExtdDirectoryInfo` background volume crawler.
pub struct BackgroundVolumeCrawler {
    pipeline: Arc<IndexPipeline>,
    volume_manager: Arc<VolumeSessionManager>,
    dir_source: Arc<dyn CrawlDirSource>,
    on_publish: Mutex<Option<SnapshotPublishCallback>>,
    state: Mutex<CrawlerState>,
    wake_cv: Condvar,
    running_atomic: AtomicBool,
    settings_generation_atomic: AtomicU64,
    paused_drives_mask: AtomicU32,
    stopping: AtomicBool,
    worker_thread: Mutex<Option<JoinHandle<()>>>,
    /// Folders whose watcher reported a change, read one at a time by `folder_sync_thread`.
    changed_folders: Mutex<ChangedFolders>,
    changed_cv: Condvar,
    folder_sync_thread: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for BackgroundVolumeCrawler {
    fn drop(&mut self) {
        self.stop();
    }
}

impl BackgroundVolumeCrawler {
    #[must_use]
    pub fn new(pipeline: Arc<IndexPipeline>, volume_manager: Arc<VolumeSessionManager>) -> Self {
        Self::with_dir_source(pipeline, volume_manager, Arc::new(Win32CrawlDirSource))
    }

    fn with_dir_source(
        pipeline: Arc<IndexPipeline>,
        volume_manager: Arc<VolumeSessionManager>,
        dir_source: Arc<dyn CrawlDirSource>,
    ) -> Self {
        Self {
            pipeline,
            volume_manager,
            dir_source,
            on_publish: Mutex::new(None),
            state: Mutex::new(CrawlerState::default()),
            wake_cv: Condvar::new(),
            running_atomic: AtomicBool::new(false),
            settings_generation_atomic: AtomicU64::new(0),
            paused_drives_mask: AtomicU32::new(0),
            stopping: AtomicBool::new(false),
            worker_thread: Mutex::new(None),
            changed_folders: Mutex::new(ChangedFolders::default()),
            changed_cv: Condvar::new(),
            folder_sync_thread: Mutex::new(None),
        }
    }

    pub fn set_snapshot_publish_callback(&self, cb: Option<SnapshotPublishCallback>) {
        *self.on_publish.lock() = cb;
    }

    pub fn start(self: &Arc<Self>) {
        {
            let mut guard = self.state.lock();
            if self.running_atomic.load(Ordering::Acquire) {
                return;
            }
            guard.last_publish = Some(Instant::now());
            self.running_atomic.store(true, Ordering::Release);
        }
        self.stopping.store(false, Ordering::Release);

        let crawler = Arc::clone(self);
        let handle = thread::Builder::new()
            .name("ff-bg-crawler".to_owned())
            .spawn(move || crawler.coordinator_loop())
            .ok();
        *self.worker_thread.lock() = handle;
        let crawler = Arc::clone(self);
        *self.folder_sync_thread.lock() = thread::Builder::new()
            .name("ff-folder-sync".to_owned())
            .spawn(move || crawler.folder_sync_loop())
            .ok();
    }

    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
        {
            let _guard = self.state.lock();
            if !self.running_atomic.swap(false, Ordering::AcqRel) {
                return;
            }
            self.wake_cv.notify_all();
        }
        {
            // Held so that the thread is either waiting, or yet to see that it must stop.
            let _guard = self.changed_folders.lock();
            self.changed_cv.notify_all();
        }
        for thread in [&self.worker_thread, &self.folder_sync_thread] {
            let handle = thread.lock().take();
            if let Some(handle) = handle {
                let _ = handle.join();
            }
        }
    }

    pub fn notify_settings_changed(&self) {
        {
            let mut guard = self.state.lock();
            guard.settings_generation = guard.settings_generation.wrapping_add(1);
            guard.drive_schedules.clear();
            guard.known_drives.clear();
            self.settings_generation_atomic
                .store(guard.settings_generation, Ordering::Release);
        }
        self.wake_cv.notify_all();
    }

    pub fn set_volume_paused(&self, drive_letter: u16, paused: bool) {
        let upper = ascii_upper_u16(drive_letter);
        let bit = drive_letter_bit(upper);
        {
            let mut guard = self.state.lock();
            if paused {
                guard.paused_drives.insert(upper);
                if bit != 0 {
                    self.paused_drives_mask.fetch_or(bit, Ordering::Release);
                }
            } else {
                guard.paused_drives.remove(&upper);
                if bit != 0 {
                    self.paused_drives_mask.fetch_and(!bit, Ordering::Release);
                }
            }
        }
        self.wake_cv.notify_all();
    }

    #[inline]
    fn should_yield(&self, drive_letter: u16, start_settings_gen: u64) -> bool {
        if self.stopping.load(Ordering::Acquire) || !self.running_atomic.load(Ordering::Acquire) {
            return true;
        }
        if self.volume_manager.is_paused() || self.volume_manager.serves_drive(drive_letter) {
            return true;
        }
        if self.settings_generation_atomic.load(Ordering::Acquire) != start_settings_gen {
            return true;
        }
        if drive_letter != 0 {
            let bit = drive_letter_bit(drive_letter);
            if bit != 0 && (self.paused_drives_mask.load(Ordering::Acquire) & bit) != 0 {
                return true;
            }
        }
        false
    }

    fn coordinator_loop(self: &Arc<Self>) {
        // SAFETY: Sets current background worker thread priority to below normal.
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        }

        let mut cached_settings: Option<(u64, Vec<VolumeSetting>)> = None;
        let mut last_idle_signature: Option<(u64, u32, u32, u32)> = None;
        let mut last_paused_look: Option<((u32, u64), bool, Instant)> = None;

        while !self.stopping.load(Ordering::Acquire) {
            let settings_gen = self.settings_generation_atomic.load(Ordering::Acquire);
            if !self.running_atomic.load(Ordering::Acquire) {
                break;
            }

            if self.should_yield(0, settings_gen) {
                last_idle_signature = None; // A drive may have changed by the time this ends.
                if self.volume_manager.is_paused() {
                    // SAFETY: `GetLogicalDrives` takes no pointers and returns a drive mask.
                    let mask = unsafe { GetLogicalDrives() };
                    // A drive may take a while, or a password, before it can be identified.
                    let up_to_date = last_paused_look.is_some_and(|(seen, all_known, at)| {
                        seen == (mask, settings_gen)
                            && (all_known || at.elapsed() < K_UNIDENTIFIED_DRIVE_INTERVAL)
                    });
                    if !up_to_date {
                        let (present, unidentified) = present_volumes(mask);
                        let all_known =
                            unidentified.is_empty() && present.iter().all(|p| p.key.is_some());
                        self.hide_absent_volumes(&present, &unidentified);
                        self.show_returned_volumes(
                            &load_settings(false).indexing,
                            &present,
                            &|_| true,
                        );
                        last_paused_look = Some(((mask, settings_gen), all_known, Instant::now()));
                    }
                }
                let mut guard = self.state.lock();
                if !self.running_atomic.load(Ordering::Acquire) {
                    break;
                }
                let _ = self.wake_cv.wait_for(&mut guard, K_PAUSE_POLL_INTERVAL);
                continue;
            }

            last_paused_look = None;
            // SAFETY: `GetLogicalDrives` takes no pointers and returns a 26-bit drive mask.
            let current_drive_mask = unsafe { GetLogicalDrives() };
            let current_paused_mask = self.paused_drives_mask.load(Ordering::Acquire);
            let served = self.volume_manager.served_volumes();
            let served_mask = served
                .iter()
                .fold(0, |mask, &(letter, _)| mask | drive_letter_bit(letter));
            let idle_sig = (
                settings_gen,
                current_drive_mask,
                current_paused_mask,
                served_mask,
            );
            if last_idle_signature == Some(idle_sig) {
                let now = Instant::now();
                let any_refresh_due = self
                    .state
                    .lock()
                    .drive_schedules
                    .iter()
                    .any(|(row, sched)| sched.is_due(now) && !served.iter().any(|(_, r)| r == row));
                if !any_refresh_due {
                    let mut guard = self.state.lock();
                    if !self.running_atomic.load(Ordering::Acquire) {
                        break;
                    }
                    let _ = self.wake_cv.wait_for(&mut guard, K_PAUSE_POLL_INTERVAL);
                    continue;
                }
            }

            let indexing_settings: &[VolumeSetting] = match &cached_settings {
                Some((gen_id, list)) if *gen_id == settings_gen => list.as_slice(),
                _ => {
                    let loaded = load_settings(false);
                    cached_settings = Some((settings_gen, loaded.indexing));
                    cached_settings
                        .as_ref()
                        .map_or(&[][..], |(_, list)| list.as_slice())
                }
            };
            let (present, unidentified) = present_volumes(current_drive_mask);
            self.hide_absent_volumes(&present, &unidentified);
            self.show_returned_volumes(indexing_settings, &present, &|letter| {
                current_paused_mask & drive_letter_bit(letter) != 0
            });
            self.volume_manager
                .forget_absent_drive_letters(current_drive_mask);
            let drives = self.discover_eligible_drives(indexing_settings);
            self.remember_drives(&drives, settings_gen);

            if drives.is_empty() {
                last_idle_signature = Some(idle_sig);
                let mut guard = self.state.lock();
                if !self.running_atomic.load(Ordering::Acquire) {
                    break;
                }
                let _ = self.wake_cv.wait_for(&mut guard, K_PAUSE_POLL_INTERVAL);
                continue;
            }
            last_idle_signature = None;

            // Track ONLY durably committed shallow-pass directory coverage separately from
            // per-pass cycle detection so any directory whose shallow read or batch write failed
            // is replayed in full during Phase 2.
            let confirmed_shallow: Arc<Mutex<HashMap<VolumeRowId, HashSet<u64>>>> =
                Arc::new(Mutex::new(HashMap::new()));

            // Phase 1a: Seed real volume root records + priority %USERPROFILE% ancestor chain.
            if let Some(user_profile) = query_user_profile_u16() {
                let user_drive = user_profile
                    .first()
                    .copied()
                    .map(ascii_upper_u16)
                    .unwrap_or(0);
                if let Some(work) = drives.iter().find(|d| d.drive_letter == user_drive)
                    && !self.should_yield(work.drive_letter, settings_gen)
                    && let Some((seed_records, target_frn)) = build_root_and_ancestor_chain(
                        self.dir_source.as_ref(),
                        &|id, parent, name| {
                            self.resolve_entry_file_ref(work.volume_row_id, id, parent, name)
                        },
                        work.drive_letter,
                        work.root_frn,
                        &user_profile,
                    )
                {
                    let seed_ok = seed_records.is_empty()
                        || self
                            .pipeline
                            .apply_mft_batch_v2(work.volume_row_id, &seed_records);
                    if seed_ok {
                        if !seed_records.is_empty() {
                            self.trigger_publish(false);
                        }
                        let mut seed_queue = VecDeque::new();
                        seed_queue.push_back((user_profile, 0usize, target_frn));
                        let _ = self.crawl_bfs(
                            work,
                            seed_queue,
                            K_SHALLOW_PASS_MAX_DEPTH,
                            K_SHALLOW_PASS_MAX_DIRS,
                            settings_gen,
                            &confirmed_shallow,
                            false,
                            &mut Vec::new(),
                        );
                    }
                }
            }

            // Phase 1b: Shallow top-3 quick pass on each eligible drive.
            for work in &drives {
                if self.should_yield(work.drive_letter, settings_gen) {
                    continue;
                }
                let root_record = make_dir_record_v2(
                    work.root_frn,
                    work.root_frn,
                    &[work.drive_letter, b':' as u16],
                );
                if !self
                    .pipeline
                    .apply_mft_batch_v2(work.volume_row_id, &[root_record])
                {
                    continue;
                }

                let root = vec![work.drive_letter, b':' as u16, b'\\' as u16];
                let mut queue = VecDeque::new();
                queue.push_back((root, 0usize, work.root_frn));
                let _ = self.crawl_bfs(
                    work,
                    queue,
                    K_SHALLOW_PASS_MAX_DEPTH,
                    K_SHALLOW_PASS_MAX_DIRS,
                    settings_gen,
                    &confirmed_shallow,
                    false,
                    &mut Vec::new(),
                );
            }

            // Phase 2: Bounded 2-drive parallel deep BFS across eligible drives.
            for chunk in drives.chunks(K_MAX_PARALLEL_DRIVES) {
                if self.stopping.load(Ordering::Acquire) {
                    break;
                }
                let mut handles = Vec::with_capacity(chunk.len());
                for work in chunk {
                    if self.should_yield(work.drive_letter, settings_gen) {
                        continue;
                    }
                    let crawler = Arc::clone(self);
                    let confirmed_ref = Arc::clone(&confirmed_shallow);
                    let w = work.clone();
                    handles.push(
                        thread::Builder::new()
                            .name(format!(
                                "ff-bg-crawl-{}",
                                char::from_u32(u32::from(w.drive_letter)).unwrap_or('X')
                            ))
                            .spawn(move || {
                                // SAFETY: Lower worker priority so interactive shell/UI stay responsive.
                                unsafe {
                                    let _ = SetThreadPriority(
                                        GetCurrentThread(),
                                        THREAD_PRIORITY_BELOW_NORMAL,
                                    );
                                }
                                let _ = crawler.run_deep_drive_pass(
                                    &w,
                                    settings_gen,
                                    &confirmed_ref,
                                    Instant::now(),
                                );
                            }),
                    );
                }
                for h in handles.into_iter().flatten() {
                    let _ = h.join();
                }
            }

            let mut guard = self.state.lock();
            if !self.running_atomic.load(Ordering::Acquire) {
                break;
            }
            let _ = self.wake_cv.wait_for(&mut guard, K_PAUSE_POLL_INTERVAL);
        }
    }

    fn run_deep_drive_pass(
        &self,
        work: &DriveWork,
        settings_gen: u64,
        confirmed_shallow: &Arc<Mutex<HashMap<VolumeRowId, HashSet<u64>>>>,
        now: Instant,
    ) -> CrawlOutcome {
        let pass_id = self
            .pipeline
            .begin_crawl_reconciliation_pass(work.volume_row_id);
        let root_record = make_dir_record_v2(
            work.root_frn,
            work.root_frn,
            &[work.drive_letter, b':' as u16],
        );
        if !self
            .pipeline
            .apply_mft_batch_v2(work.volume_row_id, &[root_record])
        {
            self.pipeline
                .abort_crawl_reconciliation_pass(work.volume_row_id, pass_id);
            let outcome = CrawlOutcome::Failed {
                root_failed: false,
                store_write_failed: true,
            };
            self.record_drive_outcome(work.volume_row_id, outcome, now);
            return outcome;
        }

        let root = vec![work.drive_letter, b':' as u16, b'\\' as u16];
        let mut queue = VecDeque::new();
        queue.push_back((root, 0usize, work.root_frn));
        let mut unread_dirs = Vec::new();
        let outcome = self.crawl_bfs(
            work,
            queue,
            usize::MAX,
            usize::MAX,
            settings_gen,
            confirmed_shallow,
            true,
            &mut unread_dirs,
        );
        self.finalize_drive_pass(work, outcome, &unread_dirs, settings_gen, pass_id, now)
    }

    fn finalize_drive_pass(
        &self,
        work: &DriveWork,
        outcome: CrawlOutcome,
        unread_dirs: &[u64],
        settings_gen: u64,
        pass_id: u64,
        now: Instant,
    ) -> CrawlOutcome {
        let final_outcome = match outcome {
            CrawlOutcome::Complete | CrawlOutcome::Partial { .. } => {
                self.sweep_drive_pass(work, outcome, unread_dirs, settings_gen, pass_id)
            }
            other => other,
        };
        // A pass that was swept is already gone; every other ending discards its evidence here.
        self.pipeline
            .abort_crawl_reconciliation_pass(work.volume_row_id, pass_id);
        if matches!(
            final_outcome,
            CrawlOutcome::Complete | CrawlOutcome::Partial { .. }
        ) {
            self.trigger_publish(true);
        }
        self.record_drive_outcome(work.volume_row_id, final_outcome, now);
        final_outcome
    }

    /// Removes the rows a finished crawl did not see, except those below `unread_dirs`: the crawl
    /// learned nothing about what those directories hold. Nothing is removed when the volume is gone.
    fn sweep_drive_pass(
        &self,
        work: &DriveWork,
        outcome: CrawlOutcome,
        unread_dirs: &[u64],
        settings_gen: u64,
        pass_id: u64,
    ) -> CrawlOutcome {
        let should_stop = || self.should_yield(work.drive_letter, settings_gen);
        if should_stop() {
            return CrawlOutcome::Interrupted;
        }
        if !self
            .dir_source
            .volume_present(work.drive_letter, &work.volume_key)
        {
            return CrawlOutcome::Failed {
                root_failed: true,
                store_write_failed: false,
            };
        }
        let unread: Vec<FileId> = unread_dirs.iter().map(|&d| FileId::from_ntfs(d)).collect();
        let swept = self.pipeline.retain_subtrees_in_crawl_pass(
            work.volume_row_id,
            pass_id,
            &unread,
            &should_stop,
        ) && self
            .pipeline
            .finish_crawl_reconciliation_pass(work.volume_row_id, pass_id)
            == crate::index_pipeline::ReconciliationPassOutcome::Completed;
        if !swept && should_stop() {
            return CrawlOutcome::Interrupted;
        }
        if outcome != CrawlOutcome::Complete {
            // Incomplete coverage never claims a finished scan, swept or not.
            return outcome;
        }
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        // The crawl covered the whole volume and swept absent rows, so it also settles a recovery
        // that a privileged scan left pending.
        if swept
            && self
                .pipeline
                .complete_reconciliation_metadata(work.volume_row_id, now_secs, None)
        {
            let _ = self
                .pipeline
                .set_scanned_rules(work.volume_row_id, &scan_rules_text(&work.setting));
            CrawlOutcome::Complete
        } else {
            CrawlOutcome::Failed {
                root_failed: false,
                store_write_failed: true,
            }
        }
    }

    fn record_drive_outcome(
        &self,
        volume_row_id: VolumeRowId,
        outcome: CrawlOutcome,
        now: Instant,
    ) {
        let mut guard = self.state.lock();
        match outcome {
            CrawlOutcome::Complete => {
                guard.drive_schedules.insert(
                    volume_row_id,
                    DriveScheduleState::Complete {
                        next_due: now + K_COMPLETED_DRIVE_REFRESH_INTERVAL,
                    },
                );
            }
            CrawlOutcome::Partial { .. } => {
                guard.drive_schedules.insert(
                    volume_row_id,
                    DriveScheduleState::Partial {
                        next_due: now + K_PARTIAL_DRIVE_REFRESH_INTERVAL,
                    },
                );
            }
            CrawlOutcome::Failed { .. } => {
                let prev_failures = match guard.drive_schedules.get(&volume_row_id) {
                    Some(DriveScheduleState::RetryPending {
                        consecutive_failures,
                        ..
                    }) => *consecutive_failures,
                    _ => 0,
                };
                let consecutive_failures = prev_failures.saturating_add(1);
                let delay = compute_retry_backoff(consecutive_failures);
                guard.drive_schedules.insert(
                    volume_row_id,
                    DriveScheduleState::RetryPending {
                        consecutive_failures,
                        next_due: now + delay,
                    },
                );
            }
            CrawlOutcome::Interrupted => {
                // Do not mark complete or defer; eligible immediately once unpaused/resumed.
                guard.drive_schedules.remove(&volume_row_id);
            }
        }
    }

    /// Takes volumes that no drive letter leads to any more out of search. Their rows are kept, and
    /// they are crawled again as soon as they are back.
    ///
    /// The volume behind one of the `unidentified` letters may be any that was not seen under
    /// another letter, so those stay.
    fn hide_absent_volumes(&self, present: &[PresentVolume], unidentified: &[u16]) {
        let served = self.volume_manager.served_volumes();
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        for volume in self.pipeline.get_all_volumes_metadata() {
            if !volume.available
                || served.iter().any(|&(_, row)| row == volume.row_id)
                || present.iter().any(|p| p.may_be(&volume.key))
                || (!unidentified.is_empty()
                    && self
                        .pipeline
                        .volume_rule_drive_letter(volume.row_id)
                        .is_none_or(|letter| unidentified.contains(&letter)))
            {
                continue;
            }
            self.pipeline
                .set_volume_available(volume.row_id, false, now_secs);
            let mut guard = self.state.lock();
            guard.drive_schedules.remove(&volume.row_id);
            guard
                .known_drives
                .retain(|_, (_, work)| work.volume_row_id != volume.row_id);
        }
    }

    /// Nothing is crawled during a pause, but drives still come and go. One that is back is shown as
    /// it was when it left, under the letter and the settings that it has now.
    fn show_returned_volumes(
        &self,
        settings: &[VolumeSetting],
        present: &[PresentVolume],
        is_paused: &dyn Fn(u16) -> bool,
    ) {
        let served = self.volume_manager.served_volumes();
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        for volume in self.pipeline.get_all_volumes_metadata() {
            if served.iter().any(|&(_, row)| row == volume.row_id) {
                continue;
            }
            let here = || present.iter().filter(|p| p.key == Some(volume.key));
            if volume.available
                && self
                    .pipeline
                    .volume_rule_drive_letter(volume.row_id)
                    .is_none_or(|letter| here().any(|p| p.letter == letter))
            {
                continue;
            }
            if let Some(back) = here().find(|p| is_paused(p.letter)) {
                let setting = find_setting(settings, back.letter);
                let enabled = setting.enabled;
                self.pipeline.set_volume_rules(volume.row_id, setting);
                // Its rules may differ under the new letter, so it is crawled after the pause.
                self.state.lock().drive_schedules.remove(&volume.row_id);
                if enabled {
                    self.pipeline
                        .set_volume_available(volume.row_id, true, now_secs);
                }
            }
        }
    }

    fn remember_drives(&self, drives: &[DriveWork], settings_gen: u64) {
        let mut guard = self.state.lock();
        if guard.settings_generation == settings_gen {
            for work in drives {
                guard
                    .known_drives
                    .insert(work.drive_letter, (settings_gen, work.clone()));
            }
        }
    }

    fn discover_eligible_drives(&self, settings: &[VolumeSetting]) -> Vec<DriveWork> {
        // Snapshot pause/schedule tables and release `state` lock before any I/O or pipeline calls.
        let (paused_drives, drive_schedules) = {
            let guard = self.state.lock();
            (guard.paused_drives.clone(), guard.drive_schedules.clone())
        };

        // Such a drive has to be shown again, however recently it was crawled.
        let hidden: HashSet<VolumeRowId> = self
            .pipeline
            .get_all_volumes_metadata()
            .into_iter()
            .filter(|volume| !volume.available)
            .map(|volume| volume.row_id)
            .collect();

        let mut out = Vec::new();
        // SAFETY: `GetLogicalDrives` takes no pointers and returns a 26-bit drive mask.
        let mask = unsafe { GetLogicalDrives() };
        let now = Instant::now();

        for idx in 0..26u32 {
            if self.stopping.load(Ordering::Acquire) {
                break;
            }
            if (mask & (1u32 << idx)) == 0 {
                continue;
            }
            let drive = b'A' as u16 + idx as u16;
            if paused_drives.contains(&drive) || self.volume_manager.serves_drive(drive) {
                continue;
            }

            let root_w = [drive, b':' as u16, b'\\' as u16, 0];
            // SAFETY: `root_w` is a valid NUL-terminated UTF-16 drive root path.
            if unsafe { GetDriveTypeW(root_w.as_ptr()) } != DRIVE_FIXED {
                continue;
            }
            let Some(key) = resolve_volume_key_for_drive_letter(drive) else {
                continue;
            };
            let setting = find_setting(settings, drive);
            let row_id = self.pipeline.resolve_volume(&key);
            if row_id.0 <= 0 {
                continue;
            }
            if !setting.enabled {
                // Entries stored before the drive was turned off must not turn up in searches.
                self.pipeline.set_volume_rules(row_id, setting);
                continue;
            }
            if let Some(sched) = drive_schedules.get(&row_id)
                && !sched.is_due(now)
                && !hidden.contains(&row_id)
                && self.pipeline.volume_rule_drive_letter(row_id) == Some(drive)
            {
                continue;
            }
            let root_path = [drive, b':' as u16, b'\\' as u16];
            let root_frn = self
                .dir_source
                .query_dir_id(&root_path)
                .and_then(|id| self.resolve_entry_file_ref(row_id, id, &root_path, &[]))
                .unwrap_or(K_NTFS_DEFAULT_ROOT_FRN);

            let now_ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            self.pipeline.set_volume_available(row_id, true, now_ts);
            self.pipeline.set_volume_rules(row_id, setting.clone());
            self.volume_manager.observe_drive_letter(drive);

            out.push(DriveWork {
                drive_letter: drive,
                volume_key: key,
                volume_row_id: row_id,
                root_frn,
                setting: setting.without_system_folder_rules(),
            });
        }
        out
    }

    fn resolve_entry_file_ref(
        &self,
        volume_row_id: VolumeRowId,
        file_id: [u8; 16],
        parent_path: &[u16],
        name_u16: &[u16],
    ) -> Option<u64> {
        let (id_low, id_high) = split_file_id(file_id);
        if id_low != 0 && id_high == 0 && (id_low & K_SYNTHETIC_PARENT_BASE) == 0 {
            return Some(id_low);
        }
        let key = if id_high != 0 {
            FallbackIdKey::WideId(file_id)
        } else {
            FallbackIdKey::NormalizedPath(normalize_path_key_u16(parent_path, name_u16))
        };
        let mut guard = self.state.lock();
        let table = guard
            .fallback_ids
            .entry(volume_row_id)
            .or_insert_with(|| FallbackIdTable::new(K_MAX_FALLBACK_IDS_PER_VOLUME));
        table.resolve_or_assign(key)
    }

    #[allow(clippy::too_many_arguments)]
    fn crawl_bfs(
        &self,
        work: &DriveWork,
        mut queue: VecDeque<(Vec<u16>, usize, u64)>,
        max_depth: usize,
        max_dirs: usize,
        settings_gen: u64,
        confirmed_shallow: &Arc<Mutex<HashMap<VolumeRowId, HashSet<u64>>>>,
        is_deep_phase: bool,
        unread_dirs: &mut Vec<u64>,
    ) -> CrawlOutcome {
        let mut visited_dirs = 0usize;
        let mut seen_in_pass: HashSet<u64> = HashSet::new();
        let mut batch = Vec::with_capacity(K_BATCH_RECORD_LIMIT);
        let mut pending_confirmed_dirs: Vec<u64> = Vec::new();
        let mut root_failed = false;
        let mut store_write_failed = false;
        let mut inaccessible_children = 0usize;
        let mut read_errors = 0usize;
        let mut unresolved_identities = 0usize;

        let flush_batch = |batch: &mut Vec<MftRecordV2>,
                           pending_dirs: &mut Vec<u64>,
                           store_write_failed: &mut bool,
                           force_publish: bool|
         -> bool {
            if batch.is_empty() {
                if !is_deep_phase && !pending_dirs.is_empty() {
                    let mut cmap = confirmed_shallow.lock();
                    cmap.entry(work.volume_row_id)
                        .or_default()
                        .extend(pending_dirs.drain(..));
                } else {
                    pending_dirs.clear();
                }
                return true;
            }
            let ok = self.pipeline.apply_mft_batch_v2(work.volume_row_id, batch);
            batch.clear();
            if ok {
                if !is_deep_phase && !pending_dirs.is_empty() {
                    let mut cmap = confirmed_shallow.lock();
                    cmap.entry(work.volume_row_id)
                        .or_default()
                        .extend(pending_dirs.drain(..));
                } else {
                    pending_dirs.clear();
                }
                self.trigger_publish(force_publish);
                true
            } else {
                pending_dirs.clear();
                *store_write_failed = true;
                false
            }
        };

        while let Some((dir_path, depth, parent_ref)) = queue.pop_front() {
            if self.should_yield(work.drive_letter, settings_gen) {
                let _ = flush_batch(
                    &mut batch,
                    &mut pending_confirmed_dirs,
                    &mut store_write_failed,
                    false,
                );
                return CrawlOutcome::Interrupted;
            }
            if visited_dirs >= max_dirs {
                break;
            }
            if !work.setting.rules.is_empty() || !work.setting.enabled {
                let dir_utf8 = wide_to_string(&dir_path);
                if !is_path_included(&work.setting, &dir_utf8) {
                    continue;
                }
            }

            let is_root = depth == 0;
            let (_, mut page_stream) = match self.dir_source.open_dir(&dir_path) {
                Ok(pair) => pair,
                Err(err) => {
                    // Every path stops resolving when the drive goes away, which must not read as
                    // "everything was deleted".
                    if is_root
                        || (err != DirOpenError::AccessDenied
                            && !self
                                .dir_source
                                .volume_present(work.drive_letter, &work.volume_key))
                    {
                        root_failed = true;
                        break;
                    }
                    match err {
                        DirOpenError::AccessDenied => inaccessible_children += 1,
                        // Deleted or renamed since its parent was listed. A renamed one still has its
                        // contents; a deleted one drops out of the next pass with its parent's entry.
                        DirOpenError::NotFound => {}
                        DirOpenError::Other(_) => read_errors += 1,
                    }
                    unread_dirs.push(parent_ref);
                    continue;
                }
            };

            // Children hang below the ID their directory's own row was stored under. ReFS directories
            // have 128-bit IDs, so that is not the 64-bit index their handle reports.
            let dir_frn = parent_ref;
            if !seen_in_pass.insert(dir_frn) {
                continue;
            }
            // During the reconciling deep pass we always emit observed entries through
            // `apply_mft_batch_v2`: unchanged rows cost zero SQLite/FTS5 writes and zero
            // compact invalidations (B2), while every live identity (including items renamed
            // into a shallow-confirmed directory between Phase 1 and Phase 2) receives exact
            // coverage credit and updated parent metadata (B1).
            let skip_duplicate_files = false;
            visited_dirs += 1;

            let mut dir_read_ok = true;
            let mut dir_write_ok = true;
            let mut dir_unresolved = false;

            loop {
                if self.should_yield(work.drive_letter, settings_gen) {
                    let _ = flush_batch(
                        &mut batch,
                        &mut pending_confirmed_dirs,
                        &mut store_write_failed,
                        false,
                    );
                    return CrawlOutcome::Interrupted;
                }

                match page_stream.next_page() {
                    DirPageRead::EndOfDirectory => break,
                    DirPageRead::ReadError | DirPageRead::Malformed => {
                        dir_read_ok = false;
                        if is_root {
                            root_failed = true;
                        } else {
                            read_errors += 1;
                        }
                        break;
                    }
                    DirPageRead::Entries(entries) => {
                        for entry in entries {
                            let Some(file_ref) = self.resolve_entry_file_ref(
                                work.volume_row_id,
                                entry.file_id,
                                &dir_path,
                                &entry.name_u16,
                            ) else {
                                unresolved_identities += 1;
                                dir_unresolved = true;
                                continue;
                            };

                            let is_dir = (entry.attributes & FILE_ATTRIBUTE_DIRECTORY) != 0;
                            let is_reparse = (entry.attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0;

                            if !skip_duplicate_files {
                                batch.push(entry.to_record(file_ref, dir_frn));
                            }

                            if is_dir
                                && !is_reparse
                                && depth < max_depth
                                && !seen_in_pass.contains(&file_ref)
                            {
                                let child_path = join_path(&dir_path, &entry.name_u16);
                                queue.push_back((child_path, depth + 1, file_ref));
                            }

                            if batch.len() >= K_BATCH_RECORD_LIMIT
                                && !flush_batch(
                                    &mut batch,
                                    &mut pending_confirmed_dirs,
                                    &mut store_write_failed,
                                    false,
                                )
                            {
                                dir_write_ok = false;
                            }
                        }
                    }
                }
            }

            if !dir_read_ok || dir_unresolved {
                unread_dirs.push(dir_frn);
            }
            if !is_deep_phase && dir_read_ok && dir_write_ok && !dir_unresolved {
                pending_confirmed_dirs.push(dir_frn);
            }
        }

        let _ = flush_batch(
            &mut batch,
            &mut pending_confirmed_dirs,
            &mut store_write_failed,
            true,
        );

        if root_failed || store_write_failed {
            CrawlOutcome::Failed {
                root_failed,
                store_write_failed,
            }
        } else if inaccessible_children > 0 || read_errors > 0 || unresolved_identities > 0 {
            CrawlOutcome::Partial {
                inaccessible_children,
                read_errors,
                unresolved_identities,
            }
        } else {
            CrawlOutcome::Complete
        }
    }

    fn trigger_publish(&self, force: bool) {
        let should_publish = {
            let mut guard = self.state.lock();
            let now = Instant::now();
            if force
                || guard
                    .last_publish
                    .is_none_or(|t| now.duration_since(t) >= K_PUBLISH_CADENCE)
            {
                guard.last_publish = Some(now);
                true
            } else {
                false
            }
        };
        if should_publish {
            let cb = self.on_publish.lock().clone();
            if let Some(cb) = cb {
                cb();
            }
        }
    }
}

/// A volume that a drive letter leads to. The serial number is unknown while it cannot be read, for
/// example because it is locked.
struct PresentVolume {
    letter: u16,
    guid: [u8; 16],
    key: Option<VolumeKey>,
}

impl PresentVolume {
    fn may_be(&self, key: &VolumeKey) -> bool {
        self.guid == key.volume_guid && self.key.is_none_or(|own| own == *key)
    }
}

/// The volumes behind the letters of `drive_mask`, and the letters of fixed drives whose volume
/// cannot be identified.
fn present_volumes(drive_mask: u32) -> (Vec<PresentVolume>, Vec<u16>) {
    let mut present = Vec::new();
    let mut unidentified = Vec::new();
    for letter in (b'A'..=b'Z').map(u16::from) {
        if drive_mask & drive_letter_bit(letter) == 0 {
            continue;
        }
        let root = [letter, b':' as u16, b'\\' as u16, 0];
        match resolve_volume_guid_for_drive_letter(letter) {
            Some(guid) => present.push(PresentVolume {
                letter,
                guid,
                key: resolve_volume_key_for_drive_letter(letter),
            }),
            // SAFETY: `root` is a valid NUL-terminated UTF-16 drive root path.
            None if unsafe { GetDriveTypeW(root.as_ptr()) } == DRIVE_FIXED
                && !is_substituted_drive(letter) =>
            {
                unidentified.push(letter);
            }
            None => {}
        }
    }
    (present, unidentified)
}

/// Whether the letter was made with `subst`: it stands for a folder and has no volume of its own.
fn is_substituted_drive(letter: u16) -> bool {
    let device = [letter, b':' as u16, 0];
    let mut target = [0u16; 512];
    // SAFETY: `device` is NUL-terminated and `target` is writable for the length passed.
    let len = unsafe { QueryDosDeviceW(device.as_ptr(), target.as_mut_ptr(), target.len() as u32) };
    let prefix: Vec<u16> = r"\??\".encode_utf16().collect();
    len > 0 && target.starts_with(&prefix)
}

fn make_dir_record_v2(frn: u64, parent_frn: u64, name: &[u16]) -> MftRecordV2 {
    let name_len = u16::try_from(name.len()).unwrap_or(u16::MAX);
    MftRecordV2 {
        fixed: MftRecordFixedV2 {
            file_reference_number: frn,
            parent_file_reference_number: parent_frn,
            file_attributes: FILE_ATTRIBUTE_DIRECTORY,
            file_name_length_chars: name_len,
            ..Default::default()
        },
        file_name: name.to_vec(),
    }
}

fn build_root_and_ancestor_chain(
    dir_source: &dyn CrawlDirSource,
    resolve_id: &FileRefResolver<'_>,
    drive_letter: u16,
    root_frn: u64,
    target_dir: &[u16],
) -> Option<(Vec<MftRecordV2>, u64)> {
    if target_dir.len() < 2 || target_dir[1] != b':' as u16 {
        return None;
    }
    let mut records = Vec::new();
    records.push(make_dir_record_v2(
        root_frn,
        root_frn,
        &[drive_letter, b':' as u16],
    ));

    let mut current_path = vec![drive_letter, b':' as u16];
    let mut current_parent_frn = root_frn;
    let mut tail = &target_dir[2..];
    while tail.first() == Some(&(b'\\' as u16)) || tail.first() == Some(&(b'/' as u16)) {
        tail = &tail[1..];
    }

    for seg in tail.split(|&ch| ch == b'\\' as u16 || ch == b'/' as u16) {
        if seg.is_empty() {
            continue;
        }
        current_path.push(b'\\' as u16);
        let parent_len = current_path.len();
        current_path.extend_from_slice(seg);
        let seg_id = dir_source.query_dir_id(&current_path)?;
        let seg_frn = resolve_id(seg_id, &current_path[..parent_len], seg)?;
        records.push(make_dir_record_v2(seg_frn, current_parent_frn, seg));
        current_parent_frn = seg_frn;
    }

    Some((records, current_parent_frn))
}

fn query_directory_file_id(dir_path: &[u16]) -> Option<[u8; 16]> {
    let mut ext = extended_api_path_u16(dir_path);
    ext.push(0);
    // SAFETY: `ext` is NUL-terminated; opens metadata-only directory handle with `OPEN_EXISTING`.
    let raw = unsafe {
        CreateFileW(
            ext.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_NO_RECALL,
            ptr::null_mut(),
        )
    };
    let guard = RawHandleGuard::from_raw(raw)?;
    query_handle_file_id(guard.as_raw())
}

/// The identity a directory listing reports for the same file.
fn query_handle_file_id(handle: HANDLE) -> Option<[u8; 16]> {
    let mut wide = FILE_ID_INFO::default();
    // SAFETY: `handle` is open and `wide` is a writable `FILE_ID_INFO` of the size passed.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            (&raw mut wide).cast::<c_void>(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if ok != 0 {
        let id = wide.FileId.Identifier;
        return (id != [0u8; 16]).then_some(id);
    }
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is an open file/directory handle and `info` is stack-allocated.
    let ok = unsafe { GetFileInformationByHandle(handle, &raw mut info) };
    if ok == 0 {
        return None;
    }
    let id = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    if id == 0 {
        return None;
    }
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&id.to_le_bytes());
    Some(bytes)
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

fn is_dot_or_dotdot(name: &[u16]) -> bool {
    (name.len() == 1 && name[0] == b'.' as u16)
        || (name.len() == 2 && name[0] == b'.' as u16 && name[1] == b'.' as u16)
}

fn ascii_upper_u16(ch: u16) -> u16 {
    if (b'a' as u16..=b'z' as u16).contains(&ch) {
        ch - 32
    } else {
        ch
    }
}

fn find_setting(settings: &[VolumeSetting], drive_letter: u16) -> VolumeSetting {
    let letter = char::from_u32(u32::from(drive_letter)).unwrap_or('C');
    VolumeSetting::for_drive(settings, letter)
}

fn query_user_profile_u16() -> Option<Vec<u16>> {
    let var = to_wide_nul("USERPROFILE");
    let mut buf = vec![0u16; MAX_PATH as usize * 2];
    // SAFETY: `var` is NUL-terminated and `buf` holds at least `buf.len()` `u16`s.
    let len = unsafe { GetEnvironmentVariableW(var.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 || (len as usize) >= buf.len() {
        return None;
    }
    buf.truncate(len as usize);
    Some(buf)
}

#[cfg(test)]
mod tests {
    use ff_protocol::commands::{VolumeId, VolumeInfo};
    use std::sync::atomic::AtomicUsize;

    use ff_protocol::settings::DirectoryRule;
    use ff_protocol::ui_protocol::{IndexedSearchRequest, IndexedSearchStatus};

    use super::*;
    use crate::index_pipeline::VolumeWriteFaultBoundary;
    use crate::privileged_connection::PrivilegedConnection;

    struct SyntheticDirSpec {
        handle_id: Option<[u8; 16]>,
        open_error: Option<DirOpenError>,
        pages: Vec<DirPageRead>,
    }

    struct SyntheticPageStream {
        pages: VecDeque<DirPageRead>,
    }

    impl DirPageStream for SyntheticPageStream {
        fn next_page(&mut self) -> DirPageRead {
            self.pages
                .pop_front()
                .unwrap_or(DirPageRead::EndOfDirectory)
        }
    }

    type DirOpenHook = Arc<dyn Fn(&str) + Send + Sync>;

    struct SyntheticCrawlDirSource {
        dirs: Mutex<HashMap<String, SyntheticDirSpec>>,
        on_open: Option<DirOpenHook>,
        /// The drive's mount state; the whole tree stops resolving once it is cleared.
        mounted: Arc<AtomicBool>,
    }

    impl SyntheticCrawlDirSource {
        fn new() -> Self {
            Self {
                dirs: Mutex::new(HashMap::new()),
                on_open: None,
                mounted: Arc::new(AtomicBool::new(true)),
            }
        }

        fn key(path: &[u16]) -> String {
            let mut s = wide_to_string(path).replace('/', "\\").to_ascii_uppercase();
            while s.len() > 3 && s.ends_with('\\') {
                s.pop();
            }
            s
        }

        fn insert_dir(&self, path: &str, handle_id: Option<u64>, pages: Vec<DirPageRead>) {
            let key = Self::key(&path.encode_utf16().collect::<Vec<u16>>());
            self.dirs.lock().insert(
                key,
                SyntheticDirSpec {
                    handle_id: handle_id.map(native_id),
                    open_error: None,
                    pages,
                },
            );
        }

        fn insert_error(&self, path: &str, err: DirOpenError) {
            let key = Self::key(&path.encode_utf16().collect::<Vec<u16>>());
            self.dirs.lock().insert(
                key,
                SyntheticDirSpec {
                    handle_id: None,
                    open_error: Some(err),
                    pages: Vec::new(),
                },
            );
        }
    }

    impl CrawlDirSource for SyntheticCrawlDirSource {
        fn open_dir(&self, path: &[u16]) -> Result<OpenedDir, DirOpenError> {
            let k = Self::key(path);
            if let Some(ref hook) = self.on_open {
                hook(&k);
            }
            if !self.mounted.load(Ordering::Acquire) {
                return Err(DirOpenError::NotFound);
            }
            let guard = self.dirs.lock();
            let Some(spec) = guard.get(&k) else {
                return Err(DirOpenError::NotFound);
            };
            if let Some(err) = spec.open_error {
                return Err(err);
            }
            let pages: VecDeque<DirPageRead> = spec
                .pages
                .iter()
                .map(|p| match p {
                    DirPageRead::Entries(v) => DirPageRead::Entries(v.clone()),
                    DirPageRead::EndOfDirectory => DirPageRead::EndOfDirectory,
                    DirPageRead::ReadError => DirPageRead::ReadError,
                    DirPageRead::Malformed => DirPageRead::Malformed,
                })
                .collect();
            Ok((spec.handle_id, Box::new(SyntheticPageStream { pages })))
        }

        fn query_dir_id(&self, path: &[u16]) -> Option<[u8; 16]> {
            let k = Self::key(path);
            self.dirs.lock().get(&k).and_then(|s| s.handle_id)
        }

        fn volume_present(&self, _drive_letter: u16, _key: &VolumeKey) -> bool {
            self.mounted.load(Ordering::Acquire)
        }

        fn locate_file(&self, _drive_letter: u16, _id: [u8; 16]) -> FileLocation {
            FileLocation::Unknown
        }
    }

    fn make_entry_with_id(name: &str, file_id: [u8; 16], is_dir: bool) -> CrawledDirEntry {
        CrawledDirEntry {
            file_id,
            creation_time: 100,
            last_modified_time: 200,
            last_access_time: 300,
            size_bytes: if is_dir { 0 } else { 128 },
            allocated_size_bytes: if is_dir { 0 } else { 4096 },
            attributes: if is_dir {
                FILE_ATTRIBUTE_DIRECTORY
            } else {
                0x20
            },
            name_u16: name.encode_utf16().collect(),
        }
    }

    fn native_id(frn: u64) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[..8].copy_from_slice(&frn.to_le_bytes());
        b
    }

    fn wide_id(low: u64, high: u64) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[..8].copy_from_slice(&low.to_le_bytes());
        b[8..].copy_from_slice(&high.to_le_bytes());
        b
    }

    #[test]
    fn deep_phase_traverses_depth_4_past_shallow_visited_ancestors() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let base = std::env::temp_dir().join(format!("ff_bg_deep_{}_{nanos}", std::process::id()));
        let deep_dir = base.join("d1").join("d2").join("d3").join("d4");
        std::fs::create_dir_all(&deep_dir).unwrap();
        std::fs::write(deep_dir.join("depth4_target.txt"), b"ok").unwrap();

        let db_path = base.join("crawl.db");
        let pipeline = Arc::new(IndexPipeline::new());
        assert!(pipeline.open(&db_path.to_string_lossy(), None));

        let base_u16: Vec<u16> = base.to_string_lossy().encode_utf16().collect();
        let drive = ascii_upper_u16(base_u16[0]);
        let key = VolumeKey::new([0x44u8; 16], 0x1122_3344);
        let vol_id = pipeline.resolve_volume(&key);
        let native = |id: [u8; 16], _: &[u16], _: &[u16]| {
            Some(u64::from_le_bytes(id[..8].try_into().unwrap()))
        };
        let root_frn = query_directory_file_id(&[drive, b':' as u16, b'\\' as u16])
            .and_then(|id| native(id, &[], &[]))
            .unwrap_or(K_NTFS_DEFAULT_ROOT_FRN);

        let prefix = format!("{}:", char::from_u32(u32::from(drive)).unwrap_or('C'));
        pipeline.set_volume_rules(
            vol_id,
            VolumeSetting {
                key: prefix,
                enabled: true,
                rules: Vec::new(),
            },
        );
        let (seed_records, seed_frn) = build_root_and_ancestor_chain(
            &Win32CrawlDirSource,
            &native,
            drive,
            root_frn,
            &base_u16,
        )
        .unwrap();
        assert!(pipeline.apply_mft_batch_v2(vol_id, &seed_records));

        let conn = Arc::new(PrivilegedConnection::new());
        let vm = Arc::new(VolumeSessionManager::new(conn, Arc::clone(&pipeline)));
        let crawler = BackgroundVolumeCrawler::new(Arc::clone(&pipeline), vm);
        crawler.running_atomic.store(true, Ordering::Release);

        let work = DriveWork {
            drive_letter: drive,
            volume_key: pipeline.get_volume_metadata(vol_id).unwrap().key,
            volume_row_id: vol_id,
            root_frn,
            setting: VolumeSetting {
                key: format!("{}:", char::from_u32(u32::from(drive)).unwrap_or('C')),
                enabled: true,
                rules: Vec::new(),
            },
        };

        let confirmed_shallow = Arc::new(Mutex::new(HashMap::new()));

        // Phase 1 shallow crawl stops at depth 3 (d1/d2/d3), so d4/depth4_target.txt is not visited yet.
        let mut q1 = VecDeque::new();
        q1.push_back((base_u16.clone(), 0usize, seed_frn));
        assert_eq!(
            crawler.crawl_bfs(
                &work,
                q1,
                K_SHALLOW_PASS_MAX_DEPTH,
                K_SHALLOW_PASS_MAX_DIRS,
                0,
                &confirmed_shallow,
                false,
                &mut Vec::new(),
            ),
            CrawlOutcome::Complete
        );

        let req = IndexedSearchRequest {
            request_id: 1,
            query: "depth4_target".encode_utf16().collect(),
            scope_path: Vec::new(),
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 8,
        };
        let after_phase1 = pipeline.search_indexed(&req, None, None);
        assert_eq!(after_phase1.candidates.len(), 0);

        // Phase 2 deep crawl must descend past shallow-visited depth 0..3 ancestors to depth 4.
        let mut q2 = VecDeque::new();
        q2.push_back((base_u16, 0usize, seed_frn));
        assert_eq!(
            crawler.crawl_bfs(
                &work,
                q2,
                usize::MAX,
                usize::MAX,
                0,
                &confirmed_shallow,
                true,
                &mut Vec::new(),
            ),
            CrawlOutcome::Complete
        );

        let after_phase2 = pipeline.search_indexed(&req, None, None);
        assert_eq!(after_phase2.status, IndexedSearchStatus::Completed);
        assert_eq!(after_phase2.candidates.len(), 1);

        pipeline.close();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn synthetic_crawler_shallow_fail_tail_fail_completion_fail_and_fake_clock_backoff() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("synth_backoff.db");
        let pipeline = Arc::new(IndexPipeline::new());
        assert!(pipeline.open(&db_path.to_string_lossy(), None));

        let key = VolumeKey::new([0x21; 16], 0x3344_5566);
        let vol_id = pipeline.resolve_volume(&key);
        pipeline.set_volume_available(vol_id, true, 1);
        pipeline.set_volume_rules(
            vol_id,
            VolumeSetting {
                key: "Z:".to_owned(),
                enabled: true,
                rules: Vec::new(),
            },
        );

        let source = Arc::new(SyntheticCrawlDirSource::new());
        source.insert_dir(
            r"Z:\",
            Some(5),
            vec![DirPageRead::Entries(vec![
                make_entry_with_id("Alpha", native_id(10), true),
                make_entry_with_id("root_file.txt", native_id(11), false),
            ])],
        );
        source.insert_dir(
            r"Z:\Alpha",
            Some(10),
            vec![DirPageRead::Entries(vec![make_entry_with_id(
                "missed_in_shallow.txt",
                native_id(12),
                false,
            )])],
        );

        let conn = Arc::new(PrivilegedConnection::new());
        let vm = Arc::new(VolumeSessionManager::new(conn, Arc::clone(&pipeline)));
        let crawler = BackgroundVolumeCrawler::with_dir_source(Arc::clone(&pipeline), vm, source);
        crawler.running_atomic.store(true, Ordering::Release);

        let work = DriveWork {
            drive_letter: b'Z' as u16,
            volume_key: pipeline.get_volume_metadata(vol_id).unwrap().key,
            volume_row_id: vol_id,
            root_frn: 5,
            setting: VolumeSetting {
                key: "Z:".to_owned(),
                enabled: true,
                rules: Vec::new(),
            },
        };

        // 1. Shallow batch fails -> confirmed_shallow stays empty, so deep pass replays Alpha!
        let confirmed_shallow = Arc::new(Mutex::new(HashMap::new()));
        let apply_count = Arc::new(AtomicUsize::new(0));
        let ac = Arc::clone(&apply_count);
        pipeline.set_volume_write_fault_injector(Some(Arc::new(move |b, _| {
            if b == VolumeWriteFaultBoundary::ApplyMftBatch {
                ac.fetch_add(1, Ordering::AcqRel) == 0
            } else {
                false
            }
        })));
        let mut q_shallow = VecDeque::new();
        q_shallow.push_back((r"Z:\".encode_utf16().collect(), 0, 5));
        let shallow_res = crawler.crawl_bfs(
            &work,
            q_shallow,
            K_SHALLOW_PASS_MAX_DEPTH,
            K_SHALLOW_PASS_MAX_DIRS,
            0,
            &confirmed_shallow,
            false,
            &mut Vec::new(),
        );
        assert_eq!(
            shallow_res,
            CrawlOutcome::Failed {
                root_failed: false,
                store_write_failed: true
            }
        );
        assert!(
            confirmed_shallow
                .lock()
                .get(&vol_id)
                .is_none_or(HashSet::is_empty),
            "failed shallow write must NOT credit confirmed_shallow"
        );

        // 2. Deep pass with MarkScanComplete refused: replays missing entries, but refuses
        //    completion and schedules capped retry backoff (10s, NOT 30 min) on fake clock!
        let t0 = Instant::now();
        pipeline.set_volume_write_fault_injector(Some(Arc::new(|b, _| {
            b == VolumeWriteFaultBoundary::MarkScanComplete
        })));
        let deep_fail = crawler.run_deep_drive_pass(&work, 0, &confirmed_shallow, t0);
        assert_eq!(
            deep_fail,
            CrawlOutcome::Failed {
                root_failed: false,
                store_write_failed: true
            }
        );
        assert!(!pipeline.get_volume_metadata(vol_id).unwrap().scan_complete);
        {
            let guard = crawler.state.lock();
            let sched = guard.drive_schedules.get(&vol_id).copied().unwrap();
            assert_eq!(
                sched,
                DriveScheduleState::RetryPending {
                    consecutive_failures: 1,
                    next_due: t0 + K_RETRY_BASE_BACKOFF
                }
            );
            assert!(!sched.is_due(t0 + Duration::from_secs(5)));
            assert!(sched.is_due(t0 + K_RETRY_BASE_BACKOFF));
        }

        // Verify missing entry from failed shallow pass WAS replayed and committed by deep pass!
        let req = IndexedSearchRequest {
            request_id: 1,
            query: "missed_in_shallow.txt".encode_utf16().collect(),
            scope_path: Vec::new(),
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 8,
        };
        assert_eq!(
            pipeline.search_indexed(&req, None, None).candidates.len(),
            1
        );

        // Second consecutive failure doubles backoff to 20s; cap stays <= 5 min.
        assert_eq!(compute_retry_backoff(2), Duration::from_secs(20));
        assert_eq!(compute_retry_backoff(10), K_RETRY_MAX_BACKOFF);

        // 3. Clearing MarkScanComplete fault allows completion -> 30-minute Complete cooldown.
        pipeline.set_volume_write_fault_injector(None);
        let t1 = t0 + K_RETRY_BASE_BACKOFF;
        let deep_ok = crawler.run_deep_drive_pass(&work, 0, &confirmed_shallow, t1);
        assert_eq!(deep_ok, CrawlOutcome::Complete);
        assert!(pipeline.get_volume_metadata(vol_id).unwrap().scan_complete);
        {
            let guard = crawler.state.lock();
            let sched = guard.drive_schedules.get(&vol_id).copied().unwrap();
            assert_eq!(
                sched,
                DriveScheduleState::Complete {
                    next_due: t1 + K_COMPLETED_DRIVE_REFRESH_INTERVAL
                }
            );
        }

        pipeline.close();
    }

    #[test]
    fn synthetic_crawler_root_denial_partial_read_inaccessible_child_and_pause() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("synth_errors.db");
        let pipeline = Arc::new(IndexPipeline::new());
        assert!(pipeline.open(&db_path.to_string_lossy(), None));

        let key = VolumeKey::new([0x22; 16], 0x7788_99AA);
        let vol_id = pipeline.resolve_volume(&key);
        pipeline.set_volume_available(vol_id, true, 1);
        let setting = VolumeSetting {
            key: "Y:".to_owned(),
            enabled: true,
            rules: vec![DirectoryRule {
                path: r"Y:\Excluded".to_owned(),
                include: false,
            }],
        };
        pipeline.set_volume_rules(vol_id, setting.clone());

        let conn = Arc::new(PrivilegedConnection::new());
        let vm = Arc::new(VolumeSessionManager::new(conn, Arc::clone(&pipeline)));
        let work = DriveWork {
            drive_letter: b'Y' as u16,
            volume_key: pipeline.get_volume_metadata(vol_id).unwrap().key,
            volume_row_id: vol_id,
            root_frn: 5,
            setting,
        };
        let confirmed = Arc::new(Mutex::new(HashMap::new()));

        // 1. Root denial -> Failed { root_failed: true } -> NOT Complete!
        let denied_src = Arc::new(SyntheticCrawlDirSource::new());
        denied_src.insert_error(r"Y:\", DirOpenError::AccessDenied);
        let c1 = BackgroundVolumeCrawler::with_dir_source(
            Arc::clone(&pipeline),
            Arc::clone(&vm),
            denied_src,
        );
        c1.running_atomic.store(true, Ordering::Release);
        let res_root = c1.run_deep_drive_pass(&work, 0, &confirmed, Instant::now());
        assert_eq!(
            res_root,
            CrawlOutcome::Failed {
                root_failed: true,
                store_write_failed: false
            }
        );
        assert!(!pipeline.get_volume_metadata(vol_id).unwrap().scan_complete);

        // 2. Partial page read (page 1 succeeds, page 2 fails), inaccessible child, and excluded dir.
        let partial_src = Arc::new(SyntheticCrawlDirSource::new());
        partial_src.insert_dir(
            r"Y:\",
            Some(5),
            vec![DirPageRead::Entries(vec![
                make_entry_with_id("LockedChild", native_id(20), true),
                make_entry_with_id("Excluded", native_id(21), true),
                make_entry_with_id("PartialDir", native_id(22), true),
            ])],
        );
        partial_src.insert_error(r"Y:\LockedChild", DirOpenError::AccessDenied);
        partial_src.insert_error(r"Y:\Excluded", DirOpenError::AccessDenied);
        partial_src.insert_dir(
            r"Y:\PartialDir",
            Some(22),
            vec![
                DirPageRead::Entries(vec![make_entry_with_id(
                    "page1_committed.txt",
                    native_id(23),
                    false,
                )]),
                DirPageRead::ReadError,
            ],
        );
        let c2 = BackgroundVolumeCrawler::with_dir_source(
            Arc::clone(&pipeline),
            Arc::clone(&vm),
            partial_src,
        );
        c2.running_atomic.store(true, Ordering::Release);
        let t0 = Instant::now();
        let res_partial = c2.run_deep_drive_pass(&work, 0, &confirmed, t0);
        // Excluded dir is ignored (NOT counted as inaccessible); LockedChild + PartialDir read error reported.
        assert_eq!(
            res_partial,
            CrawlOutcome::Partial {
                inaccessible_children: 1,
                read_errors: 1,
                unresolved_identities: 0
            }
        );
        assert!(!pipeline.get_volume_metadata(vol_id).unwrap().scan_complete);
        // Committed row from page 1 MUST be retained!
        let p1_req = IndexedSearchRequest {
            request_id: 1,
            query: "page1_committed.txt".encode_utf16().collect(),
            scope_path: Vec::new(),
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 8,
        };
        assert_eq!(
            pipeline
                .search_indexed(&p1_req, None, None)
                .candidates
                .len(),
            1
        );
        // Partial cooldown prevents tight retry loops for inaccessible system folders.
        assert_eq!(
            c2.state.lock().drive_schedules.get(&vol_id).copied(),
            Some(DriveScheduleState::Partial {
                next_due: t0 + K_PARTIAL_DRIVE_REFRESH_INTERVAL
            })
        );

        // 3. Mid-crawl pause flushes buffered rows cleanly, interrupts without marking complete,
        //    and settings change invalidates stale generation.
        let pause_trigger = Arc::new(AtomicBool::new(false));
        let pt_hook = Arc::clone(&pause_trigger);
        let pause_src_inner = SyntheticCrawlDirSource {
            dirs: Mutex::new(HashMap::new()),
            mounted: Arc::new(AtomicBool::new(true)),
            on_open: Some(Arc::new(move |dir_key| {
                if dir_key.ends_with(r"\SUBA") {
                    pt_hook.store(true, Ordering::Release);
                }
            })),
        };
        let pause_src = Arc::new(pause_src_inner);
        pause_src.insert_dir(
            r"Y:\",
            Some(5),
            vec![DirPageRead::Entries(vec![
                make_entry_with_id("SubA", native_id(30), true),
                make_entry_with_id("before_pause.txt", native_id(31), false),
            ])],
        );
        pause_src.insert_dir(
            r"Y:\SubA",
            Some(30),
            vec![DirPageRead::Entries(vec![make_entry_with_id(
                "after_pause.txt",
                native_id(32),
                false,
            )])],
        );
        let c3 = Arc::new(BackgroundVolumeCrawler::with_dir_source(
            Arc::clone(&pipeline),
            vm,
            Arc::clone(&pause_src) as Arc<dyn CrawlDirSource>,
        ));
        c3.running_atomic.store(true, Ordering::Release);
        c3.set_volume_paused(b'Y' as u16, true);
        let res_paused = c3.run_deep_drive_pass(&work, 0, &confirmed, t0);
        assert_eq!(res_paused, CrawlOutcome::Interrupted);
        assert!(!c3.state.lock().drive_schedules.contains_key(&vol_id));
        assert!(!pause_trigger.load(Ordering::Acquire));

        // Settings change bumps generation and clears schedules.
        c3.set_volume_paused(b'Y' as u16, false);
        c3.notify_settings_changed();
        let res_stale_gen = c3.run_deep_drive_pass(&work, 0, &confirmed, t0);
        assert_eq!(res_stale_gen, CrawlOutcome::Interrupted);

        pipeline.close();
    }

    #[test]
    fn synthetic_crawler_zero_and_wide_ids_stable_across_overlapping_and_reversed_walks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("synth_ids.db");
        let pipeline = Arc::new(IndexPipeline::new());
        assert!(pipeline.open(&db_path.to_string_lossy(), None));

        let key = VolumeKey::new([0x23; 16], 0xAABB_CCDD);
        let vol_id = pipeline.resolve_volume(&key);
        pipeline.set_volume_available(vol_id, true, 1);
        pipeline.set_volume_rules(
            vol_id,
            VolumeSetting {
                key: "X:".to_owned(),
                enabled: true,
                rules: Vec::new(),
            },
        );

        let dir_wide = make_entry_with_id("WideDir", wide_id(0x101, 0x99), true);
        let dir_zero = make_entry_with_id("ZeroDir", [0u8; 16], true);
        let child_wide = make_entry_with_id("wide_leaf.txt", wide_id(0x202, 0x88), false);
        let child_zero = make_entry_with_id("zero_leaf.txt", [0u8; 16], false);

        let src_fwd = Arc::new(SyntheticCrawlDirSource::new());
        src_fwd.insert_dir(
            r"X:\",
            Some(5),
            vec![DirPageRead::Entries(vec![
                dir_wide.clone(),
                dir_zero.clone(),
            ])],
        );
        src_fwd.insert_dir(
            r"X:\WideDir",
            None,
            vec![DirPageRead::Entries(vec![child_wide.clone()])],
        );
        src_fwd.insert_dir(
            r"X:\ZeroDir",
            None,
            vec![DirPageRead::Entries(vec![child_zero.clone()])],
        );

        let conn = Arc::new(PrivilegedConnection::new());
        let vm = Arc::new(VolumeSessionManager::new(conn, Arc::clone(&pipeline)));
        let crawler = BackgroundVolumeCrawler::with_dir_source(
            Arc::clone(&pipeline),
            Arc::clone(&vm),
            src_fwd,
        );
        crawler.running_atomic.store(true, Ordering::Release);

        let work = DriveWork {
            drive_letter: b'X' as u16,
            volume_key: pipeline.get_volume_metadata(vol_id).unwrap().key,
            volume_row_id: vol_id,
            root_frn: 5,
            setting: VolumeSetting {
                key: "X:".to_owned(),
                enabled: true,
                rules: Vec::new(),
            },
        };
        let confirmed = Arc::new(Mutex::new(HashMap::new()));
        assert_eq!(
            crawler.run_deep_drive_pass(&work, 0, &confirmed, Instant::now()),
            CrawlOutcome::Complete
        );

        let query_folder = |q: &str| -> String {
            let resp = pipeline.search_indexed(
                &IndexedSearchRequest {
                    request_id: 1,
                    query: q.encode_utf16().collect(),
                    scope_path: Vec::new(),
                    scope: 3,
                    sort_field: 0,
                    descending: false,
                    max_results: 8,
                },
                None,
                None,
            );
            assert_eq!(resp.candidates.len(), 1, "expected 1 hit for {q}");
            String::from_utf16_lossy(&resp.candidates[0].folder)
        };
        assert_eq!(query_folder("wide_leaf.txt"), r"X:\WideDir");
        assert_eq!(query_folder("zero_leaf.txt"), r"X:\ZeroDir");

        // Now refresh with REVERSED enumeration order on a fresh crawler instance (simulating
        // overlapping/restarted walk): deterministic fallback IDs must keep exact paths and
        // never overwrite unrelated entries!
        let src_rev = Arc::new(SyntheticCrawlDirSource::new());
        src_rev.insert_dir(
            r"X:\",
            Some(5),
            vec![DirPageRead::Entries(vec![dir_zero, dir_wide])],
        );
        src_rev.insert_dir(
            r"X:\ZeroDir",
            None,
            vec![DirPageRead::Entries(vec![child_zero])],
        );
        src_rev.insert_dir(
            r"X:\WideDir",
            None,
            vec![DirPageRead::Entries(vec![child_wide])],
        );
        let crawler_rev =
            BackgroundVolumeCrawler::with_dir_source(Arc::clone(&pipeline), vm, src_rev);
        crawler_rev.running_atomic.store(true, Ordering::Release);
        let confirmed2 = Arc::new(Mutex::new(HashMap::new()));
        assert_eq!(
            crawler_rev.run_deep_drive_pass(&work, 0, &confirmed2, Instant::now()),
            CrawlOutcome::Complete
        );

        assert_eq!(query_folder("wide_leaf.txt"), r"X:\WideDir");
        assert_eq!(query_folder("zero_leaf.txt"), r"X:\ZeroDir");

        // Verify fallback table cap reports unresolved identity instead of overwriting.
        let mut tiny_table = FallbackIdTable::new(1);
        assert!(
            tiny_table
                .resolve_or_assign(FallbackIdKey::WideId(wide_id(1, 1)))
                .is_some()
        );
        assert!(
            tiny_table
                .resolve_or_assign(FallbackIdKey::WideId(wide_id(2, 2)))
                .is_none()
        );

        pipeline.close();
    }

    #[test]
    fn b1_b2_complete_crawl_reconciles_deletions_renames_concurrent_inserts_and_zero_churn_repeat()
    {
        use ff_protocol::records::{K_USN_FIELD_MASK_ALL, UsnDeltaFixedV2, UsnDeltaV2};
        use ff_protocol::ui_protocol::IndexedSearchRequest;

        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("b1_b2_crawler.db");
        let cache_path = tmp.path().join("b1_b2_crawler.ffidx");
        let key = VolumeKey::new([0xB1; 16], 0xB100_0001);

        let pipeline = Arc::new(IndexPipeline::new());
        assert!(pipeline.open(&db_path.to_string_lossy(), None));
        let vol_id = pipeline.resolve_volume(&key);
        assert!(pipeline.set_volume_available(vol_id, true, 1));
        let setting = VolumeSetting {
            key: r"W:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        };
        pipeline.set_volume_rules(vol_id, setting.clone());

        let work = DriveWork {
            drive_letter: b'W' as u16,
            volume_key: pipeline.get_volume_metadata(vol_id).unwrap().key,
            volume_row_id: vol_id,
            root_frn: 5,
            setting,
        };

        let conn = Arc::new(PrivilegedConnection::new());
        let vm = Arc::new(VolumeSessionManager::new(conn, Arc::clone(&pipeline)));

        let search_names = |p: &IndexPipeline, q: &str| -> Vec<String> {
            let resp = p.search_indexed(
                &IndexedSearchRequest {
                    request_id: 1,
                    query: q.encode_utf16().collect(),
                    scope_path: Vec::new(),
                    scope: 3,
                    sort_field: 0,
                    descending: false,
                    max_results: 64,
                },
                None,
                None,
            );
            let mut names: Vec<String> = resp
                .candidates
                .into_iter()
                .map(|c| String::from_utf16_lossy(&c.name))
                .collect();
            names.sort();
            names
        };

        let synth_entry =
            |name: &str, frn: u64, is_dir: bool| make_entry_with_id(name, native_id(frn), is_dir);

        // --- Walk 1: Initial complete crawl with ShallowDir + DeepDir + 3 files ---
        let src1 = Arc::new(SyntheticCrawlDirSource::new());
        src1.insert_dir(
            r"W:\",
            Some(5),
            vec![DirPageRead::Entries(vec![
                synth_entry("ShallowDir", 10, true),
                synth_entry("OtherDir", 20, true),
            ])],
        );
        src1.insert_dir(
            r"W:\ShallowDir",
            Some(10),
            vec![DirPageRead::Entries(vec![
                synth_entry("stay_unchanged.txt", 100, false),
                synth_entry("delete_me.txt", 101, false),
                synth_entry("move_across_phases.txt", 102, false),
            ])],
        );
        src1.insert_dir(r"W:\OtherDir", Some(20), vec![]);

        let crawler1 =
            BackgroundVolumeCrawler::with_dir_source(Arc::clone(&pipeline), Arc::clone(&vm), src1);
        crawler1.running_atomic.store(true, Ordering::Release);
        let confirmed1 = Arc::new(Mutex::new(HashMap::new()));
        assert_eq!(
            crawler1.run_deep_drive_pass(&work, 0, &confirmed1, Instant::now()),
            CrawlOutcome::Complete
        );
        assert!(pipeline.rebuild_compact_index(Some(&cache_path)));
        assert!(!pipeline.compact_refresh_due(1));
        assert_eq!(
            search_names(&pipeline, ".txt"),
            vec![
                "delete_me.txt",
                "move_across_phases.txt",
                "stay_unchanged.txt"
            ]
        );

        // --- Walk 2: Identical repeat walk MUST trigger ZERO compact invalidation & ZERO pruning ---
        let epoch_before_repeat = pipeline.query_visible_epoch();
        let confirmed2 = Arc::new(Mutex::new(HashMap::new()));
        assert_eq!(
            crawler1.run_deep_drive_pass(&work, 0, &confirmed2, Instant::now()),
            CrawlOutcome::Complete
        );
        assert!(
            !pipeline.compact_refresh_due(1),
            "identical repeat crawl must NOT invalidate compact index"
        );
        assert_eq!(
            pipeline.query_visible_epoch(),
            epoch_before_repeat,
            "identical repeat crawl must NOT advance query_visible_epoch"
        );
        assert_eq!(
            search_names(&pipeline, ".txt"),
            vec![
                "delete_me.txt",
                "move_across_phases.txt",
                "stay_unchanged.txt"
            ]
        );

        // --- Walk 3: Delete `delete_me.txt`, move `move_across_phases.txt` into `OtherDir`,
        //     and simulate a concurrent USN insert (`late_concurrent.txt`) during the pass! ---
        let src3 = Arc::new(SyntheticCrawlDirSource::new());
        src3.insert_dir(
            r"W:\",
            Some(5),
            vec![DirPageRead::Entries(vec![
                synth_entry("ShallowDir", 10, true),
                synth_entry("OtherDir", 20, true),
            ])],
        );
        src3.insert_dir(
            r"W:\ShallowDir",
            Some(10),
            vec![DirPageRead::Entries(vec![synth_entry(
                "stay_unchanged.txt",
                100,
                false,
            )])],
        );
        src3.insert_dir(
            r"W:\OtherDir",
            Some(20),
            vec![DirPageRead::Entries(vec![synth_entry(
                "move_across_phases.txt",
                102,
                false,
            )])],
        );

        let crawler3 =
            BackgroundVolumeCrawler::with_dir_source(Arc::clone(&pipeline), Arc::clone(&vm), src3);
        crawler3.running_atomic.store(true, Ordering::Release);
        // Simulate Phase 1 shallow confirmation BEFORE Phase 2 deep pass.
        let confirmed3 = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut q_sh = VecDeque::new();
            q_sh.push_back((r"W:\".encode_utf16().collect(), 0, 5));
            let _ = crawler3.crawl_bfs(
                &work,
                q_sh,
                K_SHALLOW_PASS_MAX_DEPTH,
                K_SHALLOW_PASS_MAX_DIRS,
                0,
                &confirmed3,
                false,
                &mut Vec::new(),
            );
        }
        // Start pass, inject a concurrent live insert mid-pass, then finish deep pass.
        let pass_id = pipeline.begin_crawl_reconciliation_pass(vol_id);
        let late_name: Vec<u16> = "late_concurrent.txt".encode_utf16().collect();
        assert!(pipeline.apply_usn_batch_v2(
            vol_id,
            &[UsnDeltaV2 {
                fixed: UsnDeltaFixedV2 {
                    usn: 99,
                    file_reference_number: 200,
                    parent_file_reference_number: 20,
                    reason: 0x100,
                    field_mask: K_USN_FIELD_MASK_ALL,
                    size_bytes: 64,
                    file_attributes: 0x20,
                    file_name_length_chars: late_name.len() as u16,
                    ..Default::default()
                },
                file_name: late_name,
            }],
        ));
        // Complete the crawl manually through `crawl_bfs` + `finalize_drive_pass` under `pass_id`.
        assert!(pipeline.apply_mft_batch_v2(
            vol_id,
            &[make_dir_record_v2(5, 5, &[b'W' as u16, b':' as u16])]
        ));
        let mut q_deep = VecDeque::new();
        q_deep.push_back((r"W:\".encode_utf16().collect(), 0, 5));
        let deep_res = crawler3.crawl_bfs(
            &work,
            q_deep,
            usize::MAX,
            usize::MAX,
            0,
            &confirmed3,
            true,
            &mut Vec::new(),
        );
        assert_eq!(
            crawler3.finalize_drive_pass(&work, deep_res, &[], 0, pass_id, Instant::now()),
            CrawlOutcome::Complete
        );
        assert!(pipeline.compact_refresh_due(1));
        assert!(pipeline.rebuild_compact_index(Some(&cache_path)));

        // Deleted file is GONE; moved file is in OtherDir; concurrent insert SURVIVED!
        assert_eq!(
            search_names(&pipeline, ".txt"),
            vec![
                "late_concurrent.txt",
                "move_across_phases.txt",
                "stay_unchanged.txt"
            ]
        );

        // --- Walk 4: rows below an unreadable child (`AccessDenied`) MUST survive, while a file that is
        //     gone from the readable ShallowDir must not. ---
        let src4 = Arc::new(SyntheticCrawlDirSource::new());
        src4.insert_dir(
            r"W:\",
            Some(5),
            vec![DirPageRead::Entries(vec![
                synth_entry("ShallowDir", 10, true),
                synth_entry("OtherDir", 20, true),
            ])],
        );
        src4.insert_dir(r"W:\ShallowDir", Some(10), vec![]);
        src4.insert_error(r"W:\OtherDir", DirOpenError::AccessDenied);

        let crawler4 =
            BackgroundVolumeCrawler::with_dir_source(Arc::clone(&pipeline), Arc::clone(&vm), src4);
        crawler4.running_atomic.store(true, Ordering::Release);
        let confirmed4 = Arc::new(Mutex::new(HashMap::new()));
        assert!(matches!(
            crawler4.run_deep_drive_pass(&work, 0, &confirmed4, Instant::now()),
            CrawlOutcome::Partial {
                inaccessible_children: 1,
                ..
            }
        ));
        assert_eq!(
            search_names(&pipeline, ".txt"),
            vec!["late_concurrent.txt", "move_across_phases.txt"]
        );

        // --- Restart equality check: deleted entry stays gone across DB close/reopen ---
        pipeline.close();
        let reopened = IndexPipeline::new();
        assert!(reopened.open(&db_path.to_string_lossy(), None));
        reopened.set_volume_rules(vol_id, work.setting.clone());
        reopened.rebuild_all(|_| {});
        assert_eq!(
            search_names(&reopened, ".txt"),
            vec!["late_concurrent.txt", "move_across_phases.txt"]
        );
        reopened.close();
    }

    #[test]
    fn b3_b4_crawler_spilled_reconciliation_and_partial_abort_cleanup() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let db_path = tmp.path().join("crawler_b3_b4.db");
        let pipeline = Arc::new(IndexPipeline::new());
        assert!(pipeline.open(&db_path.to_string_lossy(), None));
        pipeline.set_reconciliation_seen_budget_bytes(2048); // 128 resident entries -> forces spilling
        let vol_id = pipeline.resolve_volume(&VolumeKey::new([0xC8; 16], 0xB304));
        assert!(pipeline.set_volume_available(vol_id, true, 1));
        let setting = VolumeSetting {
            key: r"V:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        };
        pipeline.set_volume_rules(vol_id, setting.clone());
        let conn = Arc::new(crate::privileged_connection::PrivilegedConnection::new());
        let vm = Arc::new(VolumeSessionManager::new(
            Arc::clone(&conn),
            Arc::clone(&pipeline),
        ));
        let work = DriveWork {
            drive_letter: b'V' as u16,
            volume_key: pipeline.get_volume_metadata(vol_id).unwrap().key,
            volume_row_id: vol_id,
            root_frn: 5,
            setting,
        };

        let count_recon_tmps = || -> usize {
            std::fs::read_dir(tmp.path())
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with("fastfiles.recon.")
                })
                .count()
        };

        let synth_entry =
            |name: &str, frn: u64, is_dir: bool| make_entry_with_id(name, native_id(frn), is_dir);

        // Walk 1: 400 files + 2 stale files to be pruned on walk 2.
        let src1 = Arc::new(SyntheticCrawlDirSource::new());
        src1.insert_dir(
            r"V:\",
            Some(5),
            vec![DirPageRead::Entries(vec![
                synth_entry("LiveDir", 10, true),
                synth_entry("SubDir", 20, true),
            ])],
        );
        let mut live_entries = Vec::new();
        for i in 0..400u64 {
            live_entries.push(synth_entry(&format!("doc_{i:04}.txt"), 1000 + i, false));
        }
        src1.insert_dir(
            r"V:\LiveDir",
            Some(10),
            vec![DirPageRead::Entries(live_entries.clone())],
        );
        src1.insert_dir(
            r"V:\SubDir",
            Some(20),
            vec![DirPageRead::Entries(vec![
                synth_entry("stale_a.txt", 9001, false),
                synth_entry("stale_b.txt", 9002, false),
            ])],
        );
        let crawler1 =
            BackgroundVolumeCrawler::with_dir_source(Arc::clone(&pipeline), Arc::clone(&vm), src1);
        crawler1.running_atomic.store(true, Ordering::Release);
        let confirmed = Arc::new(Mutex::new(HashMap::new()));
        assert_eq!(
            crawler1.run_deep_drive_pass(&work, 0, &confirmed, Instant::now()),
            CrawlOutcome::Complete
        );
        let d1 = pipeline.last_reconciliation_diagnostics(vol_id).unwrap();
        assert!(d1.seen_peak_resident_bytes <= 2048);
        assert!(d1.seen_spill_count > 0);
        assert_eq!(count_recon_tmps(), 0);
        assert_eq!(
            pipeline.get_volume_metadata(vol_id).unwrap().entry_count,
            405
        );

        // Walk 2: SubDir fails with AccessDenied after LiveDir spills -> MUST NOT prune stale_a/b,
        // and MUST clean up spill temp file immediately on abort!
        let src2 = Arc::new(SyntheticCrawlDirSource::new());
        src2.insert_dir(
            r"V:\",
            Some(5),
            vec![DirPageRead::Entries(vec![
                synth_entry("LiveDir", 10, true),
                synth_entry("SubDir", 20, true),
            ])],
        );
        src2.insert_dir(
            r"V:\LiveDir",
            Some(10),
            vec![DirPageRead::Entries(live_entries.clone())],
        );
        src2.insert_error(r"V:\SubDir", DirOpenError::AccessDenied);
        let crawler2 =
            BackgroundVolumeCrawler::with_dir_source(Arc::clone(&pipeline), Arc::clone(&vm), src2);
        crawler2.running_atomic.store(true, Ordering::Release);
        assert!(matches!(
            crawler2.run_deep_drive_pass(&work, 0, &confirmed, Instant::now()),
            CrawlOutcome::Partial {
                inaccessible_children: 1,
                ..
            }
        ));
        assert_eq!(count_recon_tmps(), 0);
        assert_eq!(
            pipeline.get_volume_metadata(vol_id).unwrap().entry_count,
            405
        );

        // Walk 3: Complete walk omitting stale_a/b prunes exactly those 2 while keeping all 400 live files.
        let src3 = Arc::new(SyntheticCrawlDirSource::new());
        src3.insert_dir(
            r"V:\",
            Some(5),
            vec![DirPageRead::Entries(vec![
                synth_entry("LiveDir", 10, true),
                synth_entry("SubDir", 20, true),
            ])],
        );
        src3.insert_dir(
            r"V:\LiveDir",
            Some(10),
            vec![DirPageRead::Entries(live_entries)],
        );
        src3.insert_dir(r"V:\SubDir", Some(20), vec![]);
        let crawler3 =
            BackgroundVolumeCrawler::with_dir_source(Arc::clone(&pipeline), Arc::clone(&vm), src3);
        crawler3.running_atomic.store(true, Ordering::Release);
        assert_eq!(
            crawler3.run_deep_drive_pass(&work, 0, &confirmed, Instant::now()),
            CrawlOutcome::Complete
        );
        assert_eq!(count_recon_tmps(), 0);
        assert_eq!(
            pipeline.get_volume_metadata(vol_id).unwrap().entry_count,
            403
        );
        pipeline.close();
    }

    /// Index of `X:\\` with `Keep\\Sub\\deep.txt`, `Open\\gone.txt` and `Open\\stay.txt`, crawled once.
    struct SweepFixture {
        _tmp: tempfile::TempDir,
        pipeline: Arc<IndexPipeline>,
        vm: Arc<VolumeSessionManager>,
        work: DriveWork,
    }

    impl SweepFixture {
        fn new() -> Self {
            let tmp = tempfile::TempDir::new().expect("tempdir");
            let pipeline = Arc::new(IndexPipeline::new());
            assert!(pipeline.open(&tmp.path().join("sweep.db").to_string_lossy(), None));
            let volume_key = VolumeKey::new([0xE1; 16], 0xE2);
            let vol_id = pipeline.resolve_volume(&volume_key);
            assert!(pipeline.set_volume_available(vol_id, true, 1));
            let setting = VolumeSetting {
                key: "X:".to_owned(),
                enabled: true,
                rules: Vec::new(),
            };
            pipeline.set_volume_rules(vol_id, setting.clone());
            let vm = Arc::new(VolumeSessionManager::new(
                Arc::new(PrivilegedConnection::new()),
                Arc::clone(&pipeline),
            ));
            let fixture = Self {
                _tmp: tmp,
                pipeline,
                vm,
                work: DriveWork {
                    drive_letter: b'X' as u16,
                    volume_key,
                    volume_row_id: vol_id,
                    root_frn: 5,
                    setting,
                },
            };
            let source = Self::source(true);
            assert_eq!(fixture.crawl(source), CrawlOutcome::Complete);
            assert_eq!(
                fixture.indexed_files(),
                ["deep.txt", "gone.txt", "stay.txt"]
            );
            fixture
        }

        fn source(with_gone: bool) -> SyntheticCrawlDirSource {
            let entry = |name: &str, frn, dir| make_entry_with_id(name, native_id(frn), dir);
            let source = SyntheticCrawlDirSource::new();
            let page = |entries| vec![DirPageRead::Entries(entries)];
            source.insert_dir(
                r"X:\",
                Some(5),
                page(vec![entry("Keep", 10, true), entry("Open", 20, true)]),
            );
            source.insert_dir(r"X:\Keep", Some(10), page(vec![entry("Sub", 11, true)]));
            source.insert_dir(
                r"X:\Keep\Sub",
                Some(11),
                page(vec![entry("deep.txt", 100, false)]),
            );
            let mut open = vec![entry("stay.txt", 200, false)];
            if with_gone {
                open.push(entry("gone.txt", 201, false));
            }
            source.insert_dir(r"X:\Open", Some(20), page(open));
            source
        }

        fn crawl(&self, source: SyntheticCrawlDirSource) -> CrawlOutcome {
            let crawler = BackgroundVolumeCrawler::with_dir_source(
                Arc::clone(&self.pipeline),
                Arc::clone(&self.vm),
                Arc::new(source),
            );
            crawler.running_atomic.store(true, Ordering::Release);
            crawler.run_deep_drive_pass(
                &self.work,
                0,
                &Arc::new(Mutex::new(HashMap::new())),
                Instant::now(),
            )
        }

        fn folder_of(&self, name: &str) -> String {
            let request = IndexedSearchRequest {
                request_id: 1,
                query: name.encode_utf16().collect(),
                scope_path: Vec::new(),
                scope: 3,
                sort_field: 0,
                descending: false,
                max_results: 8,
            };
            let found = self.pipeline.search_indexed(&request, None, None);
            assert_eq!(found.candidates.len(), 1, "{name}");
            wide_to_string(&found.candidates[0].folder)
        }

        fn indexed_files(&self) -> Vec<String> {
            let request = IndexedSearchRequest {
                request_id: 1,
                query: ".txt".encode_utf16().collect(),
                scope_path: Vec::new(),
                scope: 3,
                sort_field: 0,
                descending: false,
                max_results: 64,
            };
            let mut names: Vec<String> = self
                .pipeline
                .search_indexed(&request, None, None)
                .candidates
                .iter()
                .map(|c| wide_to_string(&c.name))
                .collect();
            names.sort();
            names
        }
    }

    #[test]
    fn e1_unreadable_directory_keeps_its_rows_and_deletions_elsewhere_are_swept() {
        for error in [DirOpenError::AccessDenied, DirOpenError::Other(32)] {
            let fixture = SweepFixture::new();
            let source = SweepFixture::source(false);
            source.insert_error(r"X:\Keep", error);
            assert!(matches!(
                fixture.crawl(source),
                CrawlOutcome::Partial { .. }
            ));
            assert_eq!(fixture.indexed_files(), ["deep.txt", "stay.txt"]);
        }
    }

    #[test]
    fn e1_directory_that_fails_while_being_listed_keeps_its_rows() {
        let fixture = SweepFixture::new();
        let source = SweepFixture::source(false);
        source.insert_dir(r"X:\Keep", Some(10), vec![DirPageRead::ReadError]);
        assert!(matches!(
            fixture.crawl(source),
            CrawlOutcome::Partial { .. }
        ));
        assert_eq!(fixture.indexed_files(), ["deep.txt", "stay.txt"]);
    }

    #[test]
    fn e2_directory_renamed_during_the_crawl_keeps_its_rows() {
        let fixture = SweepFixture::new();
        let source = SweepFixture::source(false);
        // The root was listed with the old name; the path no longer resolves when its turn comes.
        source.insert_error(r"X:\Keep", DirOpenError::NotFound);
        assert_eq!(fixture.crawl(source), CrawlOutcome::Complete);
        assert_eq!(fixture.indexed_files(), ["deep.txt", "stay.txt"]);
    }

    #[test]
    fn e2_drive_that_vanishes_during_the_crawl_keeps_every_row() {
        for vanish_at in [r"X:\OPEN", r"X:\KEEP\SUB"] {
            let fixture = SweepFixture::new();
            let mounted = Arc::new(AtomicBool::new(true));
            let mut source = SweepFixture::source(false);
            source.mounted = Arc::clone(&mounted);
            source.on_open = Some(Arc::new(move |path| {
                if path == vanish_at {
                    mounted.store(false, Ordering::Release);
                }
            }));
            assert_eq!(
                fixture.crawl(source),
                CrawlOutcome::Failed {
                    root_failed: true,
                    store_write_failed: false,
                }
            );
            assert_eq!(
                fixture.indexed_files(),
                ["deep.txt", "gone.txt", "stay.txt"]
            );
        }
    }

    #[test]
    fn e2_drive_that_vanished_after_the_last_directory_is_not_swept() {
        let fixture = SweepFixture::new();
        let source = SyntheticCrawlDirSource::new();
        source.mounted.store(false, Ordering::Release);
        let crawler = BackgroundVolumeCrawler::with_dir_source(
            Arc::clone(&fixture.pipeline),
            Arc::clone(&fixture.vm),
            Arc::new(source),
        );
        crawler.running_atomic.store(true, Ordering::Release);
        let work = &fixture.work;
        let pass_id = fixture
            .pipeline
            .begin_crawl_reconciliation_pass(work.volume_row_id);
        assert!(matches!(
            crawler.finalize_drive_pass(
                work,
                CrawlOutcome::Complete,
                &[],
                0,
                pass_id,
                Instant::now()
            ),
            CrawlOutcome::Failed { .. }
        ));
        assert_eq!(
            fixture.indexed_files(),
            ["deep.txt", "gone.txt", "stay.txt"]
        );
    }

    /// On ReFS a listing gives each entry a 128-bit ID, while the 64-bit index of an opened directory
    /// is a different number.
    #[test]
    fn e8_refs_directories_hold_their_children() {
        let fixture = SweepFixture::new();
        let source = SyntheticCrawlDirSource::new();
        source.insert_dir(
            r"X:\",
            Some(5),
            vec![DirPageRead::Entries(vec![make_entry_with_id(
                "Refs",
                wide_id(0, 0x701),
                true,
            )])],
        );
        source.insert_dir(
            r"X:\Refs",
            Some(0x701_0000),
            vec![DirPageRead::Entries(vec![make_entry_with_id(
                "leaf.txt",
                wide_id(3, 0x701),
                false,
            )])],
        );
        assert_eq!(fixture.crawl(source), CrawlOutcome::Complete);
        assert_eq!(fixture.folder_of("leaf.txt"), r"X:\Refs");
    }

    #[test]
    fn e8_profile_chain_uses_the_ids_that_listings_give() {
        let fixture = SweepFixture::new();
        let source = SyntheticCrawlDirSource::new();
        let dir_id = wide_id(0, 0x702);
        source.insert_dir(r"X:\Users", None, Vec::new());
        source.dirs.lock().get_mut(r"X:\USERS").unwrap().handle_id = Some(dir_id);
        let crawler =
            BackgroundVolumeCrawler::new(Arc::clone(&fixture.pipeline), Arc::clone(&fixture.vm));
        let row_id = fixture.work.volume_row_id;
        let wide = |text: &str| text.encode_utf16().collect::<Vec<u16>>();
        let (_, chain_id) = build_root_and_ancestor_chain(
            &source,
            &|id, parent, name| crawler.resolve_entry_file_ref(row_id, id, parent, name),
            b'X' as u16,
            5,
            &wide(r"X:\Users"),
        )
        .unwrap();
        assert_eq!(
            Some(chain_id),
            crawler.resolve_entry_file_ref(row_id, dir_id, &wide(r"X:\"), &wide("Users"))
        );
    }

    #[test]
    fn e6_schedule_belongs_to_the_volume_and_not_to_its_letter() {
        let fixture = SweepFixture::new();
        let crawler =
            BackgroundVolumeCrawler::new(Arc::clone(&fixture.pipeline), Arc::clone(&fixture.vm));
        crawler.running_atomic.store(true, Ordering::Release);
        let found = crawler.discover_eligible_drives(&[]);
        let first = found.first().expect("a fixed drive");
        // The volume that had this letter before was crawled a moment ago.
        crawler.record_drive_outcome(
            fixture.work.volume_row_id,
            CrawlOutcome::Complete,
            Instant::now(),
        );
        assert_eq!(crawler.discover_eligible_drives(&[]).len(), found.len());
        crawler.record_drive_outcome(first.volume_row_id, CrawlOutcome::Complete, Instant::now());
        assert_eq!(crawler.discover_eligible_drives(&[]).len(), found.len() - 1);
        // Hidden while the service had it, and back without the service.
        let row = first.volume_row_id;
        assert!(fixture.pipeline.set_volume_available(row, false, 1));
        assert_eq!(crawler.discover_eligible_drives(&[]).len(), found.len());
        assert!(fixture.pipeline.get_volume_metadata(row).unwrap().available);
    }

    #[test]
    fn e6_unplugged_drive_leaves_search_and_is_crawled_when_it_returns() {
        let fixture = SweepFixture::new();
        let crawler =
            BackgroundVolumeCrawler::new(Arc::clone(&fixture.pipeline), Arc::clone(&fixture.vm));
        let row = fixture.work.volume_row_id;
        let key = fixture.work.volume_key;
        let available = || {
            let metadata = fixture.pipeline.get_volume_metadata(row);
            metadata.unwrap().available
        };
        crawler.record_drive_outcome(row, CrawlOutcome::Complete, Instant::now());
        let locked = PresentVolume {
            letter: u16::from(b'Q'),
            guid: key.volume_guid,
            key: None,
        };
        crawler.hide_absent_volumes(&[locked], &[]);
        assert!(available());

        // It may be behind a letter that does not tell its volume, unless it had another one.
        let setting = |letter: &str| VolumeSetting {
            key: letter.to_owned(),
            enabled: true,
            rules: Vec::new(),
        };
        fixture.pipeline.set_volume_rules(row, setting("Q:"));
        crawler.hide_absent_volumes(&[], &[u16::from(b'Q')]);
        assert!(available());
        fixture.pipeline.set_volume_rules(row, setting("X:"));

        // Another volume has the letter now.
        let other = VolumeKey::new([0x77; 16], 1);
        crawler.hide_absent_volumes(
            &[PresentVolume {
                letter: u16::from(b'Q'),
                guid: other.volume_guid,
                key: Some(other),
            }],
            &[u16::from(b'Q')],
        );
        assert!(!available());
        assert!(crawler.state.lock().drive_schedules.is_empty());

        // During a pause it leaves and comes back without a crawl.
        let back = [PresentVolume {
            letter: u16::from(b'R'),
            guid: key.volume_guid,
            key: Some(key),
        }];
        let off = VolumeSetting {
            key: "R:".to_owned(),
            enabled: false,
            rules: Vec::new(),
        };
        crawler.show_returned_volumes(&[off], &back, &|_| true);
        assert!(!available(), "turned off in the settings");
        crawler.show_returned_volumes(&[], &back, &|_| false);
        assert!(!available(), "not paused, so it is crawled first");
        crawler.show_returned_volumes(&[], &back, &|_| true);
        assert!(available());
        assert_eq!(
            fixture.pipeline.volume_rule_drive_letter(row),
            Some(u16::from(b'R'))
        );
        // It may also get another letter without leaving.
        let moved = [PresentVolume {
            letter: u16::from(b'S'),
            guid: key.volume_guid,
            key: Some(key),
        }];
        crawler.record_drive_outcome(row, CrawlOutcome::Complete, Instant::now());
        crawler.show_returned_volumes(&[], &moved, &|_| true);
        assert!(
            crawler.state.lock().drive_schedules.is_empty(),
            "crawled under the rules of its new letter once the pause ends"
        );
        assert_eq!(
            fixture.pipeline.volume_rule_drive_letter(row),
            Some(u16::from(b'S'))
        );
        crawler.hide_absent_volumes(&[], &[]);
        assert!(!available());
        assert!(fixture.pipeline.set_volume_available(row, true, 2));
        assert_eq!(fixture.indexed_files().len(), 3);
    }

    /// The service indexes NTFS drives only. Others must be crawled while it is connected.
    #[test]
    fn e5_drives_the_service_does_not_serve_are_still_crawled() {
        let fixture = SweepFixture::new();
        let crawler =
            BackgroundVolumeCrawler::new(Arc::clone(&fixture.pipeline), Arc::clone(&fixture.vm));
        crawler.running_atomic.store(true, Ordering::Release);
        let found = crawler.discover_eligible_drives(&[]);
        let served = found.first().expect("a fixed drive");
        fixture.vm.mark_connected_for_testing();
        assert!(crawler.should_yield(0, 0), "the service has not said yet");
        fixture.vm.inject_volume_list_for_testing(
            vec![VolumeInfo {
                id: VolumeId(3),
                drive_letter: served.drive_letter,
            }],
            served.volume_key,
        );
        assert!(fixture.vm.is_privileged_active());
        assert!(!crawler.should_yield(0, 0));
        assert!(crawler.should_yield(served.drive_letter, 0));
        assert!(!crawler.should_yield(b'X' as u16, 0));
        let left = crawler.discover_eligible_drives(&[]);
        assert_eq!(left.len(), found.len() - 1);
        assert!(left.iter().all(|d| d.drive_letter != served.drive_letter));
    }
}
