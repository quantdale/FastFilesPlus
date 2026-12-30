//! Brings one folder's index rows up to date after its watcher reported a change, so that search
//! follows the folders the user has open without waiting for the next crawl of the whole drive.
//!
//! Only the folder's own entries are read. What a brand-new subfolder contains waits for the crawl.

use std::ptr;

use ff_protocol::records::{UsnDeltaFixedV2, UsnDeltaV2};
use ff_protocol::snapshot_format::{SnapshotDirectory, SnapshotDirectoryEntry};
use windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER;
use windows_sys::Win32::Storage::FileSystem::{
    ExtendedFileIdType, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_128, FILE_ID_DESCRIPTOR,
    FILE_ID_DESCRIPTOR_0, FileIdType, GetFinalPathNameByHandleW, OpenFileById, VOLUME_NAME_NONE,
};

use super::*;
use crate::win32_util::normalize_path_u16;

/// The watcher keeps fewer folders than this; a folder that does not fit is left to the crawl.
const K_MAX_CHANGED_FOLDERS: usize = 64;
/// Lets a burst of changes finish before the folder is read.
const K_SETTLE_DELAY: Duration = Duration::from_millis(250);
/// A folder that keeps changing is read again only after this long, and after `K_REST_FACTOR` times
/// as long as reading it took, so constant writes cost a bounded share of one thread.
const K_MIN_REST: Duration = Duration::from_secs(2);
const K_MAX_REST: Duration = Duration::from_secs(60);
const K_REST_FACTOR: u32 = 10;
const K_USN_REASON_FILE_DELETE: u32 = 0x0000_0200;

/// Folders reported changed and not yet read, one entry each however often they change.
#[derive(Default)]
pub(super) struct ChangedFolders {
    /// By folded path: when to read the folder, and its path.
    waiting: HashMap<Vec<u16>, (Instant, Vec<u16>)>,
    /// Folders read recently, and when they may be read again.
    resting: HashMap<Vec<u16>, Instant>,
}

impl ChangedFolders {
    fn key(path: &[u16]) -> Vec<u16> {
        path.iter().map(|&c| ascii_upper_u16(c)).collect()
    }

    fn note(&mut self, path: &[u16], now: Instant) {
        let key = Self::key(path);
        self.resting.retain(|_, until| *until > now);
        if self.waiting.contains_key(&key) || self.waiting.len() >= K_MAX_CHANGED_FOLDERS {
            return;
        }
        let settled = now + K_SETTLE_DELAY;
        let due = self.resting.get(&key).map_or(settled, |&t| t.max(settled));
        self.waiting.insert(key, (due, path.to_vec()));
    }

    fn next_due(&self) -> Option<Instant> {
        self.waiting.values().map(|(due, _)| *due).min()
    }

    fn take_due(&mut self, now: Instant) -> Option<Vec<u16>> {
        let key = self
            .waiting
            .iter()
            .filter(|(_, (due, _))| *due <= now)
            .min_by_key(|(_, (due, _))| *due)
            .map(|(key, _)| key.clone())?;
        self.waiting.remove(&key).map(|(_, path)| path)
    }

    fn rest(&mut self, path: &[u16], until: Instant) {
        let key = Self::key(path);
        if let Some((due, _)) = self.waiting.get_mut(&key) {
            *due = (*due).max(until);
        }
        self.resting.insert(key, until);
    }
}

/// Where a file that left its folder is now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum FileLocation {
    /// The file no longer exists.
    Deleted,
    /// It is in this folder.
    Folder(Vec<u16>),
    /// It could not be asked.
    Unknown,
}

/// Finds the folder that holds file `id` on `drive_letter`.
pub(super) fn locate_file(drive_letter: u16, id: [u8; 16]) -> FileLocation {
    let root = extended_api_path_u16(&[drive_letter, b':' as u16, b'\\' as u16]);
    let root = crate::win32_util::u16_to_wide_nul(&root);
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    // SAFETY: `root` is NUL-terminated; opens the root directory for metadata only.
    let raw_root = unsafe {
        CreateFileW(
            root.as_ptr(),
            0,
            share,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            ptr::null_mut(),
        )
    };
    let Some(volume) = RawHandleGuard::from_raw(raw_root) else {
        return FileLocation::Unknown;
    };
    let (low, high) = split_file_id(id);
    let descriptor = FILE_ID_DESCRIPTOR {
        dwSize: size_of::<FILE_ID_DESCRIPTOR>() as u32,
        Type: if high == 0 {
            FileIdType
        } else {
            ExtendedFileIdType
        },
        Anonymous: if high == 0 {
            FILE_ID_DESCRIPTOR_0 { FileId: low as i64 }
        } else {
            FILE_ID_DESCRIPTOR_0 {
                ExtendedFileId: FILE_ID_128 { Identifier: id },
            }
        },
    };
    // SAFETY: `volume` is an open handle on the volume and `descriptor` is initialized for its type.
    let raw = unsafe {
        OpenFileById(
            volume.as_raw(),
            &raw const descriptor,
            0,
            share,
            ptr::null(),
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_NO_RECALL | FILE_FLAG_OPEN_REPARSE_POINT,
        )
    };
    let Some(file) = RawHandleGuard::from_raw(raw) else {
        // SAFETY: Immediate Win32 error read after the failed open.
        return match unsafe { GetLastError() } {
            // NTFS answers "invalid parameter" for an ID that is no longer in use.
            ERROR_INVALID_PARAMETER | ERROR_FILE_NOT_FOUND => FileLocation::Deleted,
            _ => FileLocation::Unknown,
        };
    };
    let mut path = vec![0u16; 1024];
    loop {
        // SAFETY: `path` is writable for the length passed and `file` is open.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw(),
                path.as_mut_ptr(),
                path.len() as u32,
                VOLUME_NAME_NONE,
            )
        } as usize;
        if len == 0 {
            return FileLocation::Unknown;
        }
        if len < path.len() {
            path.truncate(len);
            break;
        }
        path.resize(len + 1, 0);
    }
    // A deleted file that a program still has open waits in this system folder.
    let system: Vec<u16> = r"\$EXTEND\".encode_utf16().collect();
    if ChangedFolders::key(&path).starts_with(&system) {
        return FileLocation::Deleted;
    }
    let Some(end) = path.iter().rposition(|&c| c == b'\\' as u16) else {
        return FileLocation::Unknown;
    };
    let mut folder = vec![drive_letter, b':' as u16];
    folder.extend_from_slice(&path[..end.max(1)]);
    FileLocation::Folder(folder)
}

fn parent_folder(path: &[u16]) -> Option<&[u16]> {
    if path.len() <= 3 {
        return None;
    }
    let end = path.iter().rposition(|&c| c == b'\\' as u16)?;
    // The root keeps its backslash.
    Some(&path[..end.max(3)])
}

fn is_unchanged(row: &SnapshotDirectoryEntry, entry: &CrawledDirEntry) -> bool {
    row.name == entry.name_u16
        && row.size_bytes == entry.size_bytes
        && row.allocated_size_known
        && row.allocated_size_bytes == entry.allocated_size_bytes
        && row.attributes == entry.attributes
        && row.creation_time == entry.creation_time
        && row.last_modified_time == entry.last_modified_time
}

/// Work left over from a stopped or paused sync is not lost: the crawl that follows covers it.
impl BackgroundVolumeCrawler {
    /// Tells the crawler that the contents of `path` changed. Returns at once.
    pub fn note_folder_changed(&self, path: &[u16]) {
        if !self.running_atomic.load(Ordering::Acquire) {
            return;
        }
        let path = normalize_path_u16(path);
        if path.len() < 3 || path[1] != b':' as u16 {
            return;
        }
        self.changed_folders.lock().note(&path, Instant::now());
        self.changed_cv.notify_all();
    }

    /// Makes `note_folder_changed` accept folders without starting a crawl of this computer.
    #[cfg(test)]
    pub(crate) fn accept_changed_folders_for_testing(&self) {
        self.running_atomic.store(true, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn changed_folder_count(&self) -> usize {
        self.changed_folders.lock().waiting.len()
    }

    pub(super) fn folder_sync_loop(&self) {
        // SAFETY: Lowers this thread's own priority so that the UI stays responsive.
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        }
        let mut guard = self.changed_folders.lock();
        while self.running_atomic.load(Ordering::Acquire) && !self.stopping.load(Ordering::Acquire)
        {
            let now = Instant::now();
            let Some(due) = guard.next_due() else {
                self.changed_cv.wait(&mut guard);
                continue;
            };
            if due > now {
                let _ = self.changed_cv.wait_until(&mut guard, due);
                continue;
            }
            let Some(path) = guard.take_due(now) else {
                continue;
            };
            if self.is_indexing_paused(path[0]) {
                guard.rest(&path, now + K_PAUSE_POLL_INTERVAL);
                guard.note(&path, now);
                continue;
            }
            parking_lot::MutexGuard::unlocked(&mut guard, || self.sync_changed_folder(&path));
            let took = now.elapsed();
            let rest = (took * K_REST_FACTOR).clamp(K_MIN_REST, K_MAX_REST);
            guard.rest(&path, Instant::now() + rest);
        }
    }

    fn is_indexing_paused(&self, drive_letter: u16) -> bool {
        self.volume_manager.is_paused()
            || self.paused_drives_mask.load(Ordering::Acquire) & drive_letter_bit(drive_letter) != 0
    }

    /// Reads `path` and updates its rows, on drives that the crawler indexes.
    fn sync_changed_folder(&self, path: &[u16]) {
        let known = self
            .state
            .lock()
            .known_drives
            .get(&ascii_upper_u16(path[0]))
            .cloned();
        // A drive the crawler has not reached yet is about to be read in full.
        let Some((settings_gen, work)) = known else {
            return;
        };
        if self
            .dir_source
            .volume_present(work.drive_letter, &work.volume_key)
            && self.sync_folder(&work, settings_gen, path)
        {
            self.trigger_publish(false);
        }
    }

    /// Returns whether `path` is an indexed folder whose rows are now current.
    fn sync_folder(&self, work: &DriveWork, settings_gen: u64, path: &[u16]) -> bool {
        if self.should_yield(work.drive_letter, settings_gen)
            || !is_path_included(&work.setting, &wide_to_string(path))
            || self.pipeline.is_managed_artifact_dir(path)
        {
            return false;
        }
        let parent = parent_folder(path);
        let (opened_id, mut pages) = match self.dir_source.open_dir(path) {
            Ok(opened) => opened,
            Err(DirOpenError::NotFound) => {
                // The folder itself was deleted, moved or renamed, which its parent's listing shows.
                if let Some(parent) = parent {
                    let _ = self.sync_folder(work, settings_gen, parent);
                }
                return false;
            }
            Err(_) => return false,
        };
        // The path may lead to a folder that is not indexed yet, or to another one than when it was
        // indexed. Reading the parent first settles both.
        let indexed = match self.indexed_folder(work, path, opened_id) {
            Some(indexed) => indexed,
            None => {
                let Some(parent) = parent else {
                    return false;
                };
                if !self.sync_folder(work, settings_gen, parent) {
                    return false;
                }
                let Some(indexed) = self.indexed_folder(work, path, opened_id) else {
                    return false;
                };
                indexed
            }
        };

        let folder_id = indexed.directory_id_low;
        let mut missing: HashMap<u64, &SnapshotDirectoryEntry> = indexed
            .entries
            .iter()
            .filter(|row| row.file_id_low != folder_id)
            .map(|row| (row.file_id_low, row))
            .collect();
        let mut complete = true;
        let mut batch = Vec::new();
        loop {
            if self.should_yield(work.drive_letter, settings_gen) {
                return false;
            }
            let entries = match pages.next_page() {
                DirPageRead::EndOfDirectory => break,
                DirPageRead::ReadError | DirPageRead::Malformed => {
                    complete = false;
                    break;
                }
                DirPageRead::Entries(entries) => entries,
            };
            for entry in entries {
                let Some(file_ref) = self.resolve_entry_file_ref(
                    work.volume_row_id,
                    entry.file_id,
                    path,
                    &entry.name_u16,
                ) else {
                    complete = false;
                    continue;
                };
                if missing
                    .remove(&file_ref)
                    .is_some_and(|row| is_unchanged(row, &entry))
                {
                    continue;
                }
                // The index files' own folder changes with every index write.
                if entry.attributes & FILE_ATTRIBUTE_DIRECTORY != 0
                    && self
                        .pipeline
                        .is_managed_artifact_dir(&join_path(path, &entry.name_u16))
                {
                    continue;
                }
                batch.push(entry.to_record(file_ref, folder_id));
                if batch.len() >= K_BATCH_RECORD_LIMIT {
                    if !self.pipeline.apply_mft_batch_v2(work.volume_row_id, &batch) {
                        return false;
                    }
                    batch.clear();
                }
            }
        }
        if !batch.is_empty() && !self.pipeline.apply_mft_batch_v2(work.volume_row_id, &batch) {
            return false;
        }
        if complete && !missing.is_empty() {
            let missing: Vec<(u64, bool)> = missing
                .values()
                .map(|row| (row.file_id_low, row.is_directory))
                .collect();
            self.remove_missing_entries(work, settings_gen, path, missing);
        }
        true
    }

    /// The indexed rows of `path`, if they belong to the folder that was opened as `opened_id`.
    fn indexed_folder(
        &self,
        work: &DriveWork,
        path: &[u16],
        opened_id: Option<[u8; 16]>,
    ) -> Option<SnapshotDirectory> {
        let prefix = [work.drive_letter, b':' as u16];
        let indexed =
            self.pipeline
                .export_single_directory_snapshot(work.volume_row_id, &prefix, path)?;
        let is_synthetic = |id: u64| id & K_SYNTHETIC_PARENT_BASE != 0;
        let same = opened_id
            .and_then(|id| self.resolve_entry_file_ref(work.volume_row_id, id, path, &[]))
            .is_none_or(|id| {
                // A file system without listing IDs has its rows keyed by path, which already match.
                id == indexed.directory_id_low
                    || (is_synthetic(indexed.directory_id_low) && !is_synthetic(id))
            });
        same.then_some(indexed)
    }

    /// Removes the rows of `missing` entries `(id, is_directory)` that were deleted, with everything
    /// below them. Entries that moved elsewhere keep their rows and have their new folder read.
    fn remove_missing_entries(
        &self,
        work: &DriveWork,
        settings_gen: u64,
        path: &[u16],
        missing: Vec<(u64, bool)>,
    ) {
        let mut pending: Vec<(u64, bool, bool)> = missing
            .into_iter()
            .map(|(id, is_dir)| (id, is_dir, false))
            .collect();
        let mut removed: Vec<u64> = Vec::new();
        let mut visited: HashSet<u64> = HashSet::new();
        let mut moved_to: HashSet<Vec<u16>> = HashSet::new();
        while let Some((id, is_dir, below_removed)) = pending.pop() {
            if self.should_yield(work.drive_letter, settings_gen) {
                return;
            }
            if !visited.insert(id) {
                continue;
            }
            match self.locate_indexed_file(work, id) {
                FileLocation::Deleted => {}
                FileLocation::Folder(folder) => {
                    if ChangedFolders::key(&folder) == ChangedFolders::key(path) {
                        // Created or renamed since the listing, which will be reported as well.
                        continue;
                    }
                    if is_path_included(&work.setting, &wide_to_string(&folder)) {
                        moved_to.insert(folder);
                        continue;
                    }
                }
                FileLocation::Unknown if below_removed => {}
                FileLocation::Unknown => continue,
            }
            removed.push(id);
            if is_dir {
                let Some(children) = self
                    .pipeline
                    .indexed_children(work.volume_row_id, FileId::from_ntfs(id))
                else {
                    return;
                };
                pending.extend(
                    children
                        .into_iter()
                        .map(|(child, is_dir)| (child.low, is_dir, true)),
                );
            }
        }
        // Nothing reads as present on a drive that has just been removed.
        if !self
            .dir_source
            .volume_present(work.drive_letter, &work.volume_key)
        {
            return;
        }
        // Children first, so that an interruption never leaves rows without a parent.
        removed.reverse();
        for chunk in removed.chunks(K_BATCH_RECORD_LIMIT) {
            let deltas: Vec<UsnDeltaV2> = chunk
                .iter()
                .map(|&id| UsnDeltaV2 {
                    fixed: UsnDeltaFixedV2 {
                        file_reference_number: id,
                        reason: K_USN_REASON_FILE_DELETE,
                        ..Default::default()
                    },
                    file_name: Vec::new(),
                })
                .collect();
            if self.should_yield(work.drive_letter, settings_gen)
                || !self
                    .pipeline
                    .apply_usn_batch_v2(work.volume_row_id, &deltas)
            {
                return;
            }
        }
        let now = Instant::now();
        let mut changed = self.changed_folders.lock();
        for folder in moved_to {
            changed.note(&folder, now);
        }
    }

    fn locate_indexed_file(&self, work: &DriveWork, file_ref: u64) -> FileLocation {
        let id = if file_ref & K_SYNTHETIC_PARENT_BASE == 0 {
            let mut id = [0u8; 16];
            id[..8].copy_from_slice(&file_ref.to_le_bytes());
            id
        } else {
            let guard = self.state.lock();
            match guard
                .fallback_ids
                .get(&work.volume_row_id)
                .and_then(|table| table.id_to_key.get(&file_ref))
            {
                Some(FallbackIdKey::WideId(id)) => *id,
                // Identified by its path, where it no longer is.
                Some(FallbackIdKey::NormalizedPath(_)) => return FileLocation::Deleted,
                None => return FileLocation::Unknown,
            }
        };
        self.dir_source.locate_file(work.drive_letter, id)
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use ff_protocol::ui_protocol::IndexedSearchRequest;

    use super::*;
    use crate::privileged_connection::PrivilegedConnection;

    fn wide(path: &Path) -> Vec<u16> {
        path.to_string_lossy().encode_utf16().collect()
    }

    /// A real folder on a fixed drive with its ancestors indexed, and a crawler that never crawls.
    struct Fixture {
        _index_dir: tempfile::TempDir,
        dir: tempfile::TempDir,
        pipeline: Arc<IndexPipeline>,
        crawler: Arc<BackgroundVolumeCrawler>,
        work: DriveWork,
    }

    impl Fixture {
        fn new() -> Self {
            Self::with_setting(|_| Vec::new())
        }

        fn with_setting(
            rules: impl Fn(&Path) -> Vec<ff_protocol::settings::DirectoryRule>,
        ) -> Self {
            let index_dir = tempfile::tempdir().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let pipeline = Arc::new(IndexPipeline::new());
            assert!(pipeline.open(&index_dir.path().join("sync.db").to_string_lossy(), None));
            // `tempdir` may hand out a short (8.3) path; the index knows long names only.
            let base = Self::real_path(dir.path());
            let drive = ascii_upper_u16(wide(&base)[0]);
            let volume_key = resolve_volume_key_for_drive_letter(drive).unwrap();
            let volume_row_id = pipeline.resolve_volume(&volume_key);
            assert!(pipeline.set_volume_available(volume_row_id, true, 1));
            let setting = VolumeSetting {
                key: format!("{}:", char::from_u32(u32::from(drive)).unwrap()),
                enabled: true,
                rules: rules(&base),
            };
            pipeline.set_volume_rules(volume_row_id, setting.clone());
            let volume_manager = Arc::new(VolumeSessionManager::new(
                Arc::new(PrivilegedConnection::new()),
                Arc::clone(&pipeline),
            ));
            let crawler = Arc::new(BackgroundVolumeCrawler::new(
                Arc::clone(&pipeline),
                volume_manager,
            ));
            crawler.running_atomic.store(true, Ordering::Release);
            let root = [drive, b':' as u16, b'\\' as u16];
            let resolve = |id, parent: &[u16], name: &[u16]| {
                crawler.resolve_entry_file_ref(volume_row_id, id, parent, name)
            };
            let root_frn = query_directory_file_id(&root)
                .and_then(|id| resolve(id, &root, &[]))
                .unwrap();
            let (records, _) = build_root_and_ancestor_chain(
                &Win32CrawlDirSource,
                &resolve,
                drive,
                root_frn,
                &wide(&base),
            )
            .unwrap();
            assert!(pipeline.apply_mft_batch_v2(volume_row_id, &records));
            let work = DriveWork {
                drive_letter: drive,
                volume_key,
                volume_row_id,
                root_frn,
                setting,
            };
            crawler.remember_drives(std::slice::from_ref(&work), 0);
            Self {
                _index_dir: index_dir,
                dir,
                pipeline,
                crawler,
                work,
            }
        }

        fn real_path(path: &Path) -> PathBuf {
            let full = path.canonicalize().unwrap();
            PathBuf::from(full.to_string_lossy().trim_start_matches(r"\\?\"))
        }

        fn base(&self) -> PathBuf {
            Self::real_path(self.dir.path())
        }

        fn sync(&self, folder: &Path) {
            self.crawler.sync_changed_folder(&wide(folder));
        }

        /// Reads the folders that the last sync asked for.
        fn sync_queued(&self) {
            let later = Instant::now() + K_MAX_REST;
            loop {
                let next = self.crawler.changed_folders.lock().take_due(later);
                let Some(path) = next else { return };
                self.crawler.sync_changed_folder(&path);
            }
        }

        /// The folders in which search finds a file called `name`.
        fn found_in(&self, name: &str) -> Vec<PathBuf> {
            let request = IndexedSearchRequest {
                request_id: 1,
                query: name.encode_utf16().collect(),
                scope_path: Vec::new(),
                scope: 3,
                sort_field: 0,
                descending: false,
                max_results: 32,
            };
            self.pipeline
                .search_indexed(&request, None, None)
                .candidates
                .iter()
                .map(|c| PathBuf::from(wide_to_string(&c.folder)))
                .collect()
        }
    }

    #[test]
    fn e3_created_renamed_and_deleted_files_reach_search() {
        let fixture = Fixture::new();
        let base = fixture.base();
        std::fs::write(base.join("sync_first.dat"), b"1").unwrap();
        std::fs::write(base.join("sync_second.dat"), b"2").unwrap();
        fixture.sync(&base);
        assert_eq!(fixture.found_in("sync_first"), std::slice::from_ref(&base));
        assert_eq!(fixture.found_in("sync_second"), std::slice::from_ref(&base));

        std::fs::rename(base.join("sync_first.dat"), base.join("sync_renamed.dat")).unwrap();
        std::fs::remove_file(base.join("sync_second.dat")).unwrap();
        fixture.sync(&base);
        assert!(fixture.found_in("sync_first").is_empty());
        assert!(fixture.found_in("sync_second").is_empty());
        assert_eq!(fixture.found_in("sync_renamed"), [base]);
    }

    #[test]
    fn e3_folder_not_indexed_yet_is_reached_through_its_parents() {
        let fixture = Fixture::new();
        let nested = fixture.base().join("one").join("two");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("sync_nested.dat"), b"1").unwrap();
        fixture.sync(&nested);
        assert_eq!(fixture.found_in("sync_nested"), [nested]);
    }

    #[test]
    fn e3_moved_folder_keeps_its_contents_in_search() {
        let fixture = Fixture::new();
        let base = fixture.base();
        let (from, to) = (base.join("from"), base.join("to"));
        std::fs::create_dir_all(from.join("moving")).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(from.join("moving").join("sync_inside.dat"), b"1").unwrap();
        fixture.sync(&from.join("moving"));
        fixture.sync(&to);

        std::fs::rename(from.join("moving"), to.join("moving")).unwrap();
        // Only the source folder is watched.
        fixture.sync(&from);
        fixture.sync_queued();
        assert_eq!(fixture.found_in("sync_inside"), [to.join("moving")]);
    }

    #[test]
    fn e3_deleted_folder_takes_its_contents_out_of_search() {
        let fixture = Fixture::new();
        let base = fixture.base();
        let nested = base.join("doomed").join("deep");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("sync_doomed.dat"), b"1").unwrap();
        std::fs::write(nested.join("sync_saved.dat"), b"1").unwrap();
        fixture.sync(&nested);
        assert_eq!(
            fixture.found_in("sync_doomed"),
            std::slice::from_ref(&nested)
        );

        std::fs::rename(nested.join("sync_saved.dat"), base.join("sync_saved.dat")).unwrap();
        std::fs::remove_dir_all(base.join("doomed")).unwrap();
        // The watch on the deleted folder reports the change.
        fixture.sync(&nested);
        fixture.sync_queued();
        assert!(fixture.found_in("sync_doomed").is_empty());
        assert!(fixture.found_in("doomed").is_empty());
        assert_eq!(fixture.found_in("sync_saved"), [base]);
    }

    #[test]
    fn e3_excluded_folders_and_the_index_folder_stay_out() {
        let fixture = Fixture::with_setting(|base| {
            vec![ff_protocol::settings::DirectoryRule {
                path: base.join("private").to_string_lossy().into_owned(),
                include: false,
            }]
        });
        let base = fixture.base();
        let private = base.join("private");
        let managed = base.join("managed");
        for dir in [&private, &managed] {
            std::fs::create_dir(dir).unwrap();
            std::fs::write(dir.join("sync_hidden.dat"), b"1").unwrap();
        }
        fixture.pipeline.add_managed_artifact_data_dir(&managed);
        fixture.sync(&base);
        fixture.sync(&private);
        fixture.sync(&managed);
        assert!(fixture.found_in("sync_hidden").is_empty());
    }

    #[test]
    fn e3_reads_that_fail_or_a_missing_drive_remove_nothing() {
        struct Failing {
            present: bool,
        }
        struct BrokenStream;
        impl DirPageStream for BrokenStream {
            fn next_page(&mut self) -> DirPageRead {
                DirPageRead::ReadError
            }
        }
        impl CrawlDirSource for Failing {
            fn open_dir(&self, path: &[u16]) -> Result<OpenedDir, DirOpenError> {
                Win32CrawlDirSource
                    .open_dir(path)
                    .map(|(id, _)| (id, Box::new(BrokenStream) as Box<dyn DirPageStream>))
            }
            fn query_dir_id(&self, path: &[u16]) -> Option<[u8; 16]> {
                Win32CrawlDirSource.query_dir_id(path)
            }
            fn volume_present(&self, _: u16, _: &VolumeKey) -> bool {
                self.present
            }
            fn locate_file(&self, _: u16, _: [u8; 16]) -> FileLocation {
                FileLocation::Deleted
            }
        }
        for present in [true, false] {
            let fixture = Fixture::new();
            let base = fixture.base();
            std::fs::write(base.join("sync_kept.dat"), b"1").unwrap();
            fixture.sync(&base);
            let failing = BackgroundVolumeCrawler::with_dir_source(
                Arc::clone(&fixture.pipeline),
                Arc::clone(&fixture.crawler.volume_manager),
                Arc::new(Failing { present }),
            );
            failing.running_atomic.store(true, Ordering::Release);
            failing.remember_drives(std::slice::from_ref(&fixture.work), 0);
            failing.sync_changed_folder(&wide(&base));
            assert_eq!(fixture.found_in("sync_kept"), [base]);
        }
    }

    #[test]
    fn e3_unchanged_folder_costs_no_index_write() {
        let fixture = Fixture::new();
        let base = fixture.base();
        std::fs::write(base.join("sync_same.dat"), b"1").unwrap();
        fixture.sync(&base);
        let epoch = fixture.pipeline.query_visible_epoch();
        fixture.sync(&base);
        assert_eq!(fixture.pipeline.query_visible_epoch(), epoch);
    }

    #[test]
    fn e3_started_crawler_picks_up_a_reported_folder() {
        let fixture = Fixture::new();
        let base = fixture.base();
        std::fs::write(base.join("sync_live.dat"), b"1").unwrap();
        let worker = {
            let crawler = Arc::clone(&fixture.crawler);
            thread::spawn(move || crawler.folder_sync_loop())
        };
        fixture.crawler.note_folder_changed(&wide(&base));
        let deadline = Instant::now() + Duration::from_secs(20);
        while fixture.found_in("sync_live").is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(fixture.found_in("sync_live"), [base]);
        fixture.crawler.stop();
        worker.join().unwrap();
    }

    #[test]
    fn e3_constant_changes_are_read_at_a_bounded_rate() {
        let path = |i: usize| format!(r"C:\Dir{i}").encode_utf16().collect::<Vec<u16>>();
        let mut folders = ChangedFolders::default();
        let start = Instant::now();
        for _ in 0..100_000 {
            folders.note(&path(0), start);
        }
        assert_eq!(folders.waiting.len(), 1);
        let first = start + K_SETTLE_DELAY;
        assert!(folders.take_due(start).is_none());
        assert_eq!(folders.take_due(first), Some(path(0)));

        // Changes reported while the folder is being read wait until it has rested.
        folders.note(&path(0), first);
        folders.rest(&path(0), first + K_MIN_REST);
        assert_eq!(folders.next_due(), Some(first + K_MIN_REST));
        assert_eq!(folders.take_due(first + K_MIN_REST), Some(path(0)));

        for i in 0..K_MAX_CHANGED_FOLDERS * 2 {
            folders.note(&path(i), start);
        }
        assert_eq!(folders.waiting.len(), K_MAX_CHANGED_FOLDERS);
    }
}
