//! Pure-Rust archive creation & extraction (`zip`, `tar`, `flate2`) with strict
//! Zip-Slip canonical traversal guard and cooperative cancellation (`ArchiveOperations.*`).

use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};

use flate2::read::GzDecoder;
use parking_lot::Mutex;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const K_MAX_METADATA_LISTING_BYTES: usize = 32 * 1024 * 1024;
const K_COPY_CHUNK_BYTES: usize = 64 * 1024;
const K_MAX_EXTRACT_BYTES: u64 = 512 * 1024 * 1024;
const K_BOMB_RATIO_THRESHOLD_BYTES: u64 = 4 * 1024 * 1024;
const K_MAX_BOMB_RATIO: u64 = 100;

struct ExtractBudget {
    compressed_bytes: u64,
    extracted_bytes: u64,
}

impl ExtractBudget {
    fn new(compressed_bytes: u64) -> Self {
        Self {
            compressed_bytes,
            extracted_bytes: 0,
        }
    }

    fn record_bytes(&mut self, added: u64) -> Result<(), String> {
        self.extracted_bytes = self
            .extracted_bytes
            .checked_add(added)
            .ok_or_else(|| "Archive uncompressed size overflowed safety limit.".to_owned())?;
        if self.extracted_bytes > K_MAX_EXTRACT_BYTES {
            return Err("Archive extraction exceeds 512 MiB safety limit.".to_owned());
        }
        if self.extracted_bytes > K_BOMB_RATIO_THRESHOLD_BYTES
            && self.extracted_bytes > self.compressed_bytes.saturating_mul(K_MAX_BOMB_RATIO)
        {
            return Err("Archive blocked by decompression bomb ratio guard.".to_owned());
        }
        Ok(())
    }
}

fn copy_cancellable_bounded<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    cancelled: &AtomicBool,
    budget: &mut ExtractBudget,
) -> Result<(), String> {
    let mut buf = [0u8; K_COPY_CHUNK_BYTES];
    loop {
        if cancelled.load(Ordering::Relaxed) {
            return Err("Operation cancelled.".to_owned());
        }
        let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        budget.record_bytes(n as u64)?;
        writer.write_all(&buf[..n]).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Completion payload emitted by asynchronous archive operations.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ArchiveOperationResult {
    pub succeeded: bool,
    pub summary: String,
    pub output_path: String,
}

/// Returns `true` if `path` has a supported extractable archive extension
/// (`.zip`, `.tar`, `.tgz`, `.gz`, `.jar`, `.nupkg`, `.whl`).
#[must_use]
pub fn is_supported_archive_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [".zip", ".tar", ".tgz", ".gz", ".jar", ".nupkg", ".whl"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

/// Validates an archive entry relative path against Zip-Slip traversal,
/// NUL bytes, drive/UNC prefixes, absolute paths, and `..` components.
pub fn validate_archive_entry_path(raw_entry_name: &str) -> Result<PathBuf, String> {
    if raw_entry_name.is_empty() || raw_entry_name.contains('\0') {
        return Err("Archive entry path is empty or contains NUL.".to_owned());
    }
    if raw_entry_name.starts_with('/') || raw_entry_name.starts_with('\\') {
        return Err(format!(
            "Archive entry uses absolute path: {raw_entry_name}"
        ));
    }
    let normalized = raw_entry_name.replace('\\', "/");
    if normalized.len() >= 2 && normalized.as_bytes()[1] == b':' {
        return Err(format!("Archive entry uses drive prefix: {raw_entry_name}"));
    }

    let mut clean = PathBuf::new();
    for segment in normalized.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(format!("Zip-Slip traversal blocked: {raw_entry_name}"));
        }
        if segment.contains(':') {
            return Err(format!("Invalid colon in archive entry: {raw_entry_name}"));
        }
        clean.push(segment);
    }
    Ok(clean)
}

fn ensure_within_root(dest_root: &Path, candidate: &Path) -> Result<(), String> {
    let canonical_root = fs::canonicalize(dest_root).map_err(|e| e.to_string())?;
    let mut check_ancestor = candidate;
    let mut tail: Vec<String> = Vec::new();
    while !check_ancestor.exists() {
        if let Some(name) = check_ancestor.file_name() {
            tail.push(name.to_string_lossy().into_owned());
        }
        let Some(parent) = check_ancestor.parent() else {
            break;
        };
        check_ancestor = parent;
    }
    let mut resolved = fs::canonicalize(check_ancestor).map_err(|e| e.to_string())?;
    for seg in tail.into_iter().rev() {
        resolved.push(seg);
    }
    if !resolved.starts_with(&canonical_root) {
        return Err("Archive entry escapes destination directory.".to_owned());
    }
    // Check clean component invariant too.
    for comp in candidate.components() {
        if matches!(comp, Component::ParentDir) {
            return Err("Archive path contains parent traversal.".to_owned());
        }
    }
    Ok(())
}

fn generate_unique_output_path(dest_dir: &Path, base_stem: &str, ext: &str) -> PathBuf {
    let first = dest_dir.join(format!("{base_stem}{ext}"));
    if !first.exists() {
        return first;
    }
    for n in 2..100_000u32 {
        let candidate = dest_dir.join(format!("{base_stem} ({n}){ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    first
}

fn copy_cancellable<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    let mut buf = [0u8; K_COPY_CHUNK_BYTES];
    loop {
        if cancelled.load(Ordering::Relaxed) {
            return Err("Operation cancelled.".to_owned());
        }
        let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n]).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn add_path_to_zip<W: Write + io::Seek>(
    writer: &mut ZipWriter<W>,
    src_path: &Path,
    archive_rel: &str,
    cancelled: &AtomicBool,
) -> Result<usize, String> {
    if cancelled.load(Ordering::Relaxed) {
        return Err("Operation cancelled.".to_owned());
    }
    let meta = fs::symlink_metadata(src_path).map_err(|e| e.to_string())?;
    if meta.file_type().is_symlink() {
        return Ok(0);
    }
    if meta.is_dir() {
        let dir_name = if archive_rel.ends_with('/') {
            archive_rel.to_owned()
        } else {
            format!("{archive_rel}/")
        };
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        writer
            .add_directory(dir_name, opts)
            .map_err(|e| e.to_string())?;
        let mut count = 0usize;
        for entry in fs::read_dir(src_path).map_err(|e| e.to_string())? {
            if cancelled.load(Ordering::Relaxed) {
                return Err("Operation cancelled.".to_owned());
            }
            let entry = entry.map_err(|e| e.to_string())?;
            let child_name = entry.file_name().to_string_lossy().into_owned();
            let child_rel = format!("{archive_rel}/{child_name}");
            count += add_path_to_zip(writer, &entry.path(), &child_rel, cancelled)?;
        }
        return Ok(count);
    }

    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    writer
        .start_file(archive_rel, opts)
        .map_err(|e| e.to_string())?;
    let mut f = File::open(src_path).map_err(|e| e.to_string())?;
    copy_cancellable(&mut f, writer, cancelled)?;
    Ok(1)
}

/// Synchronously compresses `source_paths` into a new ZIP inside `destination_directory`.
pub fn compress_to_zip_sync(
    source_paths: &[String],
    destination_directory: &str,
    cancelled: &AtomicBool,
) -> ArchiveOperationResult {
    if source_paths.is_empty() || destination_directory.is_empty() {
        return ArchiveOperationResult {
            succeeded: false,
            summary: "No items selected to compress.".to_owned(),
            output_path: String::new(),
        };
    }

    let dest_dir = Path::new(destination_directory);
    if !dest_dir.is_dir() {
        return ArchiveOperationResult {
            succeeded: false,
            summary: "Destination directory does not exist.".to_owned(),
            output_path: String::new(),
        };
    }

    let stem = if source_paths.len() == 1 {
        Path::new(&source_paths[0])
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("Archive")
            .to_owned()
    } else {
        "Archive".to_owned()
    };
    let out_path = generate_unique_output_path(dest_dir, &stem, ".zip");
    let out_str = out_path.to_string_lossy().into_owned();

    let file = match File::create(&out_path) {
        Ok(f) => f,
        Err(err) => {
            return ArchiveOperationResult {
                succeeded: false,
                summary: format!("Failed to create archive: {err}"),
                output_path: String::new(),
            };
        }
    };

    let mut writer = ZipWriter::new(file);
    let mut file_count = 0usize;
    for src in source_paths {
        let p = Path::new(src);
        let Some(leaf) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        match add_path_to_zip(&mut writer, p, leaf, cancelled) {
            Ok(n) => file_count += n,
            Err(err) => {
                drop(writer);
                let _ = fs::remove_file(&out_path);
                return ArchiveOperationResult {
                    succeeded: false,
                    summary: err,
                    output_path: String::new(),
                };
            }
        }
    }

    if let Err(err) = writer.finish() {
        let _ = fs::remove_file(&out_path);
        return ArchiveOperationResult {
            succeeded: false,
            summary: format!("Failed to finalize ZIP: {err}"),
            output_path: String::new(),
        };
    }

    ArchiveOperationResult {
        succeeded: true,
        summary: format!(
            "Created {} ({file_count} file{})",
            out_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("archive.zip"),
            if file_count == 1 { "" } else { "s" }
        ),
        output_path: out_str,
    }
}

fn extract_zip_sync(
    archive_path: &Path,
    extract_dir: &Path,
    cancelled: &AtomicBool,
    compressed_bytes: u64,
) -> Result<usize, String> {
    let file = File::open(archive_path).map_err(|e| e.to_string())?;
    let mut archive = ZipArchive::new(BufReader::new(file)).map_err(|e| e.to_string())?;

    // First pass: validate all entries against Zip-Slip, total listing metadata, and declared size/ratio bounds.
    let mut total_name_bytes = 0usize;
    let mut declared_budget = ExtractBudget::new(compressed_bytes);
    let mut validated: Vec<(usize, PathBuf, bool)> = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        if cancelled.load(Ordering::Relaxed) {
            return Err("Operation cancelled.".to_owned());
        }
        let entry = archive.by_index(i).map_err(|e| e.to_string())?;
        let raw_name = entry.name().map_err(|e| e.to_string())?.into_owned();
        total_name_bytes = total_name_bytes.saturating_add(raw_name.len());
        if total_name_bytes > K_MAX_METADATA_LISTING_BYTES {
            return Err("Archive metadata exceeds 32 MiB safety limit.".to_owned());
        }
        let rel = validate_archive_entry_path(&raw_name)?;
        if entry.is_symlink() {
            return Err(format!("Refusing symlink entry in archive: {raw_name}"));
        }
        let is_dir = entry.is_dir();
        if !is_dir {
            declared_budget.record_bytes(entry.size())?;
        }
        if !rel.as_os_str().is_empty() {
            validated.push((i, rel, is_dir));
        }
    }

    fs::create_dir_all(extract_dir).map_err(|e| e.to_string())?;
    let mut runtime_budget = ExtractBudget::new(compressed_bytes);
    let mut extracted = 0usize;
    for (idx, rel, is_dir) in validated {
        if cancelled.load(Ordering::Relaxed) {
            return Err("Operation cancelled.".to_owned());
        }
        let target = extract_dir.join(&rel);
        ensure_within_root(extract_dir, &target)?;
        if is_dir {
            fs::create_dir_all(&target).map_err(|e| e.to_string())?;
            continue;
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut entry = archive.by_index(idx).map_err(|e| e.to_string())?;
        let mut out = File::create(&target).map_err(|e| e.to_string())?;
        copy_cancellable_bounded(&mut entry, &mut out, cancelled, &mut runtime_budget)?;
        extracted += 1;
    }

    Ok(extracted)
}

fn extract_tar_reader<R: Read>(
    mut archive: tar::Archive<R>,
    extract_dir: &Path,
    cancelled: &AtomicBool,
    compressed_bytes: u64,
) -> Result<usize, String> {
    fs::create_dir_all(extract_dir).map_err(|e| e.to_string())?;
    let mut total_name_bytes = 0usize;
    let mut budget = ExtractBudget::new(compressed_bytes);
    let mut extracted = 0usize;
    let entries = archive.entries().map_err(|e| e.to_string())?;
    for entry_res in entries {
        if cancelled.load(Ordering::Relaxed) {
            return Err("Operation cancelled.".to_owned());
        }
        let mut entry = entry_res.map_err(|e| e.to_string())?;
        let entry_type = entry.header().entry_type();
        if entry_type.is_symlink() || entry_type.is_hard_link() {
            return Err("Refusing link entry inside TAR archive.".to_owned());
        }
        let raw_path = entry
            .path()
            .map_err(|e| e.to_string())?
            .to_string_lossy()
            .into_owned();
        total_name_bytes = total_name_bytes.saturating_add(raw_path.len());
        if total_name_bytes > K_MAX_METADATA_LISTING_BYTES {
            return Err("Archive metadata exceeds 32 MiB safety limit.".to_owned());
        }
        let rel = validate_archive_entry_path(&raw_path)?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        let target = extract_dir.join(&rel);
        ensure_within_root(extract_dir, &target)?;
        if entry_type.is_dir() {
            fs::create_dir_all(&target).map_err(|e| e.to_string())?;
        } else if entry_type.is_file() {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let mut out = File::create(&target).map_err(|e| e.to_string())?;
            copy_cancellable_bounded(&mut entry, &mut out, cancelled, &mut budget)?;
            extracted += 1;
        }
    }
    Ok(extracted)
}

/// Synchronously extracts `archive_path` into a new subfolder inside `destination_directory`.
pub fn extract_archive_sync(
    archive_path: &str,
    destination_directory: &str,
    cancelled: &AtomicBool,
) -> ArchiveOperationResult {
    if !is_supported_archive_path(archive_path) {
        return ArchiveOperationResult {
            succeeded: false,
            summary: "Unsupported archive format.".to_owned(),
            output_path: String::new(),
        };
    }

    let src = Path::new(archive_path);
    let dest_dir = Path::new(destination_directory);
    if !src.is_file() || !dest_dir.is_dir() {
        return ArchiveOperationResult {
            succeeded: false,
            summary: "Archive or destination directory is missing.".to_owned(),
            output_path: String::new(),
        };
    }

    let compressed_bytes = fs::metadata(src).map_or(0, |m| m.len());
    let lower = archive_path.to_ascii_lowercase();
    let base_stem = if lower.ends_with(".tar.gz") {
        src.file_name()
            .and_then(|s| s.to_str())
            .and_then(|s| s.get(..s.len().saturating_sub(".tar.gz".len())))
            .filter(|s| !s.is_empty())
            .unwrap_or("Extracted")
            .to_owned()
    } else {
        src.file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("Extracted")
            .to_owned()
    };

    let extract_dir = generate_unique_output_path(dest_dir, &base_stem, "");
    let res: Result<usize, String> = if lower.ends_with(".zip")
        || lower.ends_with(".jar")
        || lower.ends_with(".nupkg")
        || lower.ends_with(".whl")
    {
        extract_zip_sync(src, &extract_dir, cancelled, compressed_bytes)
    } else if lower.ends_with(".tar") {
        File::open(src).map_err(|e| e.to_string()).and_then(|f| {
            extract_tar_reader(
                tar::Archive::new(BufReader::new(f)),
                &extract_dir,
                cancelled,
                compressed_bytes,
            )
        })
    } else if lower.ends_with(".tgz") || lower.ends_with(".tar.gz") {
        File::open(src).map_err(|e| e.to_string()).and_then(|f| {
            let gz = GzDecoder::new(BufReader::new(f));
            extract_tar_reader(
                tar::Archive::new(gz),
                &extract_dir,
                cancelled,
                compressed_bytes,
            )
        })
    } else if lower.ends_with(".gz") {
        File::open(src).map_err(|e| e.to_string()).and_then(|f| {
            fs::create_dir_all(&extract_dir).map_err(|e| e.to_string())?;
            let out_name = src
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("extracted");
            let clean_rel = validate_archive_entry_path(out_name)?;
            let target = extract_dir.join(clean_rel);
            ensure_within_root(&extract_dir, &target)?;
            let mut gz = GzDecoder::new(BufReader::new(f));
            let mut out = File::create(&target).map_err(|e| e.to_string())?;
            let mut budget = ExtractBudget::new(compressed_bytes);
            copy_cancellable_bounded(&mut gz, &mut out, cancelled, &mut budget)?;
            Ok(1)
        })
    } else {
        Err("Unsupported archive format.".to_owned())
    };

    match res {
        Ok(count) => ArchiveOperationResult {
            succeeded: true,
            summary: format!(
                "Extracted {count} file{}",
                if count == 1 { "" } else { "s" }
            ),
            output_path: extract_dir.to_string_lossy().into_owned(),
        },
        Err(err) => {
            let _ = fs::remove_dir_all(&extract_dir);
            ArchiveOperationResult {
                succeeded: false,
                summary: err,
                output_path: String::new(),
            }
        }
    }
}

struct TrackedWorker {
    handle: JoinHandle<()>,
    done: Arc<AtomicBool>,
}

/// Owns tracked background archive threads and cooperative cancellation state.
pub struct ArchiveWorker {
    cancelled: Arc<AtomicBool>,
    workers: Mutex<Vec<TrackedWorker>>,
    destroying: Mutex<bool>,
}

impl Default for ArchiveWorker {
    fn default() -> Self {
        Self::new()
    }
}

impl ArchiveWorker {
    #[must_use]
    pub fn new() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            workers: Mutex::new(Vec::new()),
            destroying: Mutex::new(false),
        }
    }

    pub fn compress_to_zip_async<F>(
        &self,
        source_paths: Vec<String>,
        destination_directory: String,
        on_complete: F,
    ) where
        F: FnOnce(ArchiveOperationResult) + Send + 'static,
    {
        self.launch_task(move |cancelled| {
            let res = compress_to_zip_sync(&source_paths, &destination_directory, &cancelled);
            on_complete(res);
        });
    }

    pub fn extract_archive_async<F>(
        &self,
        archive_path: String,
        destination_directory: String,
        on_complete: F,
    ) where
        F: FnOnce(ArchiveOperationResult) + Send + 'static,
    {
        self.launch_task(move |cancelled| {
            let res = extract_archive_sync(&archive_path, &destination_directory, &cancelled);
            on_complete(res);
        });
    }

    fn launch_task<F>(&self, task: F)
    where
        F: FnOnce(Arc<AtomicBool>) + Send + 'static,
    {
        let destroying = self.destroying.lock();
        if *destroying {
            return;
        }
        let mut workers = self.workers.lock();
        // Reclaim finished workers before spawning a new one.
        let mut still_running = Vec::with_capacity(workers.len());
        for w in workers.drain(..) {
            if w.done.load(Ordering::Acquire) {
                let _ = w.handle.join();
            } else {
                still_running.push(w);
            }
        }
        *workers = still_running;

        let cancelled = Arc::clone(&self.cancelled);
        let done = Arc::new(AtomicBool::new(false));
        let done_flag = Arc::clone(&done);
        let handle = thread::spawn(move || {
            task(cancelled);
            done_flag.store(true, Ordering::Release);
        });
        workers.push(TrackedWorker { handle, done });
        drop(workers);
        drop(destroying);
    }

    pub fn cancel_and_join(&self) {
        self.cancelled.store(true, Ordering::Release);
        *self.destroying.lock() = true;
        let drained: Vec<TrackedWorker> = {
            let mut workers = self.workers.lock();
            workers.drain(..).collect()
        };
        for w in drained {
            let _ = w.handle.join();
        }
    }
}

impl Drop for ArchiveWorker {
    fn drop(&mut self) {
        self.cancel_and_join();
    }
}

/// Facade struct exported as `ArchiveOperations`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ArchiveOperations;

impl ArchiveOperations {
    #[must_use]
    pub fn is_supported_archive_path(path: &str) -> bool {
        is_supported_archive_path(path)
    }

    pub fn compress_to_zip_sync(
        source_paths: &[String],
        destination_directory: &str,
        cancelled: &AtomicBool,
    ) -> ArchiveOperationResult {
        compress_to_zip_sync(source_paths, destination_directory, cancelled)
    }

    pub fn extract_archive_sync(
        archive_path: &str,
        destination_directory: &str,
        cancelled: &AtomicBool,
    ) -> ArchiveOperationResult {
        extract_archive_sync(archive_path, destination_directory, cancelled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip_slip_guard_rejects_traversal_and_absolute_paths() {
        assert!(validate_archive_entry_path("../evil.txt").is_err());
        assert!(validate_archive_entry_path("sub/../../evil.txt").is_err());
        assert!(validate_archive_entry_path("sub\\..\\evil.txt").is_err());
        assert!(validate_archive_entry_path("/etc/passwd").is_err());
        assert!(validate_archive_entry_path(r"\Windows\System32").is_err());
        assert!(validate_archive_entry_path(r"C:\evil.txt").is_err());
        assert!(validate_archive_entry_path("a\0b.txt").is_err());

        let clean = validate_archive_entry_path("folder/sub/ok.txt").expect("valid path");
        assert_eq!(clean, PathBuf::from("folder").join("sub").join("ok.txt"));
    }

    #[test]
    fn pure_rust_zip_round_trip_and_zip_slip_rejection() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src_dir = dir.path().join("src");
        fs::create_dir_all(src_dir.join("nested")).expect("mkdir");
        fs::write(src_dir.join("hello.txt"), b"fastfiles-zip").expect("write1");
        fs::write(src_dir.join("nested").join("deep.txt"), b"deep-payload").expect("write2");

        let out_dir = dir.path().join("out");
        fs::create_dir_all(&out_dir).expect("mkdir out");

        let cancel = AtomicBool::new(false);
        let compressed = compress_to_zip_sync(
            &[src_dir.to_string_lossy().into_owned()],
            &out_dir.to_string_lossy(),
            &cancel,
        );
        assert!(
            compressed.succeeded,
            "compress failed: {}",
            compressed.summary
        );
        let zip_path = PathBuf::from(&compressed.output_path);
        assert!(zip_path.is_file());

        let extract_parent = dir.path().join("extracted");
        fs::create_dir_all(&extract_parent).expect("mkdir extract");
        let extracted = extract_archive_sync(
            &compressed.output_path,
            &extract_parent.to_string_lossy(),
            &cancel,
        );
        assert!(extracted.succeeded, "extract failed: {}", extracted.summary);
        let out_root = PathBuf::from(&extracted.output_path);
        assert_eq!(
            fs::read(out_root.join("src").join("hello.txt")).expect("read1"),
            b"fastfiles-zip"
        );
        assert_eq!(
            fs::read(out_root.join("src").join("nested").join("deep.txt")).expect("read2"),
            b"deep-payload"
        );

        // Craft a malicious ZIP with a `../escape.txt` entry and ensure extraction rejects it cleanly.
        let evil_zip = dir.path().join("evil.zip");
        {
            let f = File::create(&evil_zip).expect("create evil");
            let mut w = ZipWriter::new(f);
            w.start_file("../escape.txt", SimpleFileOptions::default())
                .expect("start_file");
            w.write_all(b"pwn").expect("write");
            w.finish().expect("finish");
        }
        let evil_out = dir.path().join("evil_out");
        fs::create_dir_all(&evil_out).expect("mkdir evil_out");
        let evil_res = extract_archive_sync(
            &evil_zip.to_string_lossy(),
            &evil_out.to_string_lossy(),
            &cancel,
        );
        assert!(!evil_res.succeeded);
        assert!(!dir.path().join("escape.txt").exists());
    }
}
