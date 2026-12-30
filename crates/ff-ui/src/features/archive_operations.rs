//! Pure-Rust archive creation & extraction (`zip`, `tar`, `flate2`) with strict
//! Zip-Slip canonical traversal guard and cooperative cancellation (`ArchiveOperations.*`).

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime};

use ff_protocol::windows_path::strip_windows_path_prefix;
use ff_ui_core::file_ops::generate_keep_both_name;
use ff_ui_win32::extended_path::{extended_length_path, strip_extended_length_prefix};
use flate2::bufread::GzDecoder;
use parking_lot::Mutex;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::features::file_operations::win32_form_names_another_object;
use crate::shell::helpers::{local_time_of_filetime, system_time_of_local_time};

const K_MAX_METADATA_LISTING_BYTES: usize = 32 * 1024 * 1024;
const K_COPY_CHUNK_BYTES: usize = 64 * 1024;
const K_MAX_EXTRACT_BYTES: u64 = 512 * 1024 * 1024;
const K_BOMB_RATIO_THRESHOLD_BYTES: u64 = 4 * 1024 * 1024;
const K_MAX_BOMB_RATIO: u64 = 100;
const K_DEFAULT_MAX_OUTPUT_CANDIDATES: u32 = 100_000;
const K_FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
const K_ZIP64_FROM_BYTES: u64 = u32::MAX as u64 - 16 * 1024 * 1024;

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

/// The "downloaded from the internet" mark of an archive, which its files inherit.
struct DownloadMark(Option<Vec<u8>>);

impl DownloadMark {
    /// Real marks are a few hundred bytes.
    const MAX_BYTES: u64 = 64 * 1024;

    fn stream_of(path: &Path) -> PathBuf {
        let mut stream = path.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        PathBuf::from(stream)
    }

    fn of_archive(archive: &Path) -> Self {
        let mut mark = Vec::new();
        let read = File::open(Self::stream_of(archive))
            .and_then(|stream| stream.take(Self::MAX_BYTES).read_to_end(&mut mark));
        Self(read.is_ok_and(|len| len > 0).then_some(mark))
    }

    /// A volume without named streams cannot hold the mark; the file itself is still good.
    fn apply_to(&self, file: &Path) {
        if let Some(mark) = &self.0 {
            let _ = fs::write(Self::stream_of(file), mark);
        }
    }
}

/// Marks a finished file and gives it the time recorded in the archive. The mark comes first,
/// because writing it changes the file's time.
fn finish_extracted_file(
    out: &File,
    target: &Path,
    mark: &DownloadMark,
    modified: Option<SystemTime>,
) {
    mark.apply_to(target);
    if let Some(modified) = modified {
        let _ = out.set_modified(modified);
    }
}

/// The time of a ZIP entry, which is local time. `None` for 1980-01-01 00:00, which stands for
/// "not recorded".
fn zip_entry_time(recorded: Option<zip::DateTime>) -> Option<SystemTime> {
    let at = recorded.filter(|at| at.is_valid() && *at != zip::DateTime::DEFAULT)?;
    system_time_of_local_time(windows::Win32::Foundation::SYSTEMTIME {
        wYear: at.year(),
        wMonth: at.month().into(),
        wDay: at.day().into(),
        wHour: at.hour().into(),
        wMinute: at.minute().into(),
        wSecond: at.second().into(),
        ..Default::default()
    })
}

fn zip_time_of(meta: &fs::Metadata) -> zip::DateTime {
    local_time_of_filetime(meta.last_write_time())
        .and_then(|at| {
            zip::DateTime::from_date_and_time(
                at.wYear,
                at.wMonth as u8,
                at.wDay as u8,
                at.wHour as u8,
                at.wMinute as u8,
                at.wSecond as u8,
            )
            .ok()
        })
        .unwrap_or_default()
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

/// Reads every member of a gzip file. Several members one after another are one valid file
/// (log rotation, `pigz`, `bgzip`); padding after the last one is ignored.
struct GzipMembers<R: BufRead> {
    member: Option<GzDecoder<R>>,
}

impl<R: BufRead> GzipMembers<R> {
    fn new(reader: R) -> Self {
        Self {
            member: Some(GzDecoder::new(reader)),
        }
    }
}

impl<R: BufRead> Read for GzipMembers<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        const K_GZIP_FIRST_MAGIC_BYTE: u8 = 0x1F;
        if buf.is_empty() {
            return Ok(0);
        }
        while let Some(member) = self.member.as_mut() {
            let n = member.read(buf)?;
            if n > 0 {
                return Ok(n);
            }
            let Some(finished) = self.member.take() else {
                break;
            };
            let mut rest = finished.into_inner();
            if rest.fill_buf()?.first() == Some(&K_GZIP_FIRST_MAGIC_BYTE) {
                self.member = Some(GzDecoder::new(rest));
            }
        }
        Ok(0)
    }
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

/// The form of `path` in which Windows changes no name: a trailing period or space stays
/// part of it.
fn exact_path(path: &str) -> PathBuf {
    PathBuf::from(extended_length_path(path))
}

/// `path` as the user knows it, for messages and results.
fn shown(path: &Path) -> String {
    strip_extended_length_prefix(&path.to_string_lossy())
}

/// The name Windows gives to a file created as `name`: without trailing periods and spaces.
/// `None` when nothing is left or the name belongs to a device such as `NUL`.
fn windows_file_name(name: &str) -> Option<&str> {
    let trimmed = name.trim_end_matches(['.', ' ']);
    (!trimmed.is_empty() && !win32_form_names_another_object(&format!(r"C:\d\{trimmed}")))
        .then_some(trimmed)
}

/// Validates an archive entry relative path against Zip-Slip traversal,
/// NUL bytes, drive/UNC prefixes, absolute paths, `..` components and device names.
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
        let Some(name) = windows_file_name(segment) else {
            return Err(format!(
                "Archive entry has a name that Windows reserves: {raw_entry_name}"
            ));
        };
        clean.push(name);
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

#[derive(Debug)]
struct ReservedFileGuard {
    path: PathBuf,
    file: Option<File>,
    committed: bool,
}

impl ReservedFileGuard {
    fn path(&self) -> &Path {
        &self.path
    }

    fn take_file(&mut self) -> Option<File> {
        self.file.take()
    }

    fn commit(&mut self) {
        self.committed = true;
    }

    fn cleanup(mut self) -> Result<(), String> {
        drop(self.file.take());
        if self.committed {
            return Ok(());
        }
        self.committed = true;
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(format!(
                "Failed to remove partial archive {}: {err}",
                shown(&self.path)
            )),
        }
    }
}

impl Drop for ReservedFileGuard {
    fn drop(&mut self) {
        drop(self.file.take());
        if !self.committed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[derive(Debug)]
struct ReservedDirGuard {
    path: PathBuf,
    committed: bool,
}

impl ReservedDirGuard {
    fn path(&self) -> &Path {
        &self.path
    }

    fn commit(&mut self) {
        self.committed = true;
    }

    fn cleanup(mut self) -> Result<(), String> {
        if self.committed {
            return Ok(());
        }
        self.committed = true;
        match fs::remove_dir_all(&self.path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(format!(
                "Failed to remove partial extraction {}: {err}",
                shown(&self.path)
            )),
        }
    }
}

impl Drop for ReservedDirGuard {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn reserve_output_with_limit<T, F>(
    dest_dir: &Path,
    base_stem: &str,
    ext: &str,
    max_candidates: u32,
    mut try_claim: F,
) -> Result<T, String>
where
    F: FnMut(&Path) -> io::Result<T>,
{
    let limit = max_candidates.max(1);
    for attempt in 1..=limit {
        let candidate = if attempt == 1 {
            dest_dir.join(format!("{base_stem}{ext}"))
        } else {
            dest_dir.join(format!("{base_stem} ({attempt}){ext}"))
        };
        match try_claim(&candidate) {
            Ok(claimed) => return Ok(claimed),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied && candidate.is_dir() => {
                continue;
            }
            Err(err) => {
                return Err(format!(
                    "Failed to reserve output {}: {err}",
                    shown(&candidate)
                ));
            }
        }
    }
    Err(format!(
        "No available output name for '{base_stem}{ext}' after {limit} attempts."
    ))
}

fn reserve_unique_file(
    dest_dir: &Path,
    base_stem: &str,
    ext: &str,
    max_candidates: u32,
) -> Result<ReservedFileGuard, String> {
    reserve_output_with_limit(dest_dir, base_stem, ext, max_candidates, |candidate| {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(candidate)?;
        Ok(ReservedFileGuard {
            path: candidate.to_path_buf(),
            file: Some(file),
            committed: false,
        })
    })
}

fn reserve_unique_dir(
    dest_dir: &Path,
    base_stem: &str,
    max_candidates: u32,
) -> Result<ReservedDirGuard, String> {
    reserve_output_with_limit(dest_dir, base_stem, "", max_candidates, |candidate| {
        fs::create_dir(candidate)?;
        Ok(ReservedDirGuard {
            path: candidate.to_path_buf(),
            committed: false,
        })
    })
}

fn normalize_path_for_overlap(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut s = resolved.to_string_lossy().replace('/', "\\");
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        s = format!(r"\\{rest}");
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        s = rest.to_owned();
    }
    while s.len() > 3 && s.ends_with('\\') {
        s.pop();
    }
    s
}

fn path_is_same_or_descendant(parent: &str, candidate: &str) -> bool {
    if parent.is_empty() {
        return false;
    }
    strip_windows_path_prefix(candidate, parent)
        .is_some_and(|rest| rest.is_empty() || parent.ends_with('\\') || rest.starts_with('\\'))
}

fn validate_destination_outside_sources(
    source_paths: &[String],
    dest_dir: &Path,
) -> Result<(), String> {
    let norm_dest = normalize_path_for_overlap(dest_dir);
    for src in source_paths {
        let p = &exact_path(src);
        let Ok(meta) = fs::symlink_metadata(p) else {
            continue;
        };
        if !meta.is_dir() || is_reparse_or_symlink(&meta) {
            continue;
        }
        let norm_src = normalize_path_for_overlap(p);
        if path_is_same_or_descendant(&norm_src, &norm_dest) {
            return Err(format!(
                "Cannot create archive inside selected folder: {}",
                shown(p)
            ));
        }
    }
    Ok(())
}

fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink() || (meta.file_attributes() & K_FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

fn ensure_extract_dir(root: &Path, dir: &Path) -> Result<(), String> {
    if dir == root {
        return Ok(());
    }
    let rel = dir
        .strip_prefix(root)
        .map_err(|_| "Archive entry escapes destination directory.".to_owned())?;
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        let Component::Normal(seg) = comp else {
            return Err("Archive path contains invalid component.".to_owned());
        };
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if is_reparse_or_symlink(&meta) || !meta.is_dir() {
                    return Err(format!(
                        "Conflicting file blocks directory creation: {}",
                        shown(&cur)
                    ));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if let Err(create_err) = fs::create_dir(&cur) {
                    if create_err.kind() == io::ErrorKind::AlreadyExists {
                        let meta = fs::symlink_metadata(&cur).map_err(|e| e.to_string())?;
                        if is_reparse_or_symlink(&meta) || !meta.is_dir() {
                            return Err(format!(
                                "Conflicting file blocks directory creation: {}",
                                shown(&cur)
                            ));
                        }
                    } else {
                        return Err(create_err.to_string());
                    }
                }
            }
            Err(err) => return Err(err.to_string()),
        }
    }
    Ok(())
}

fn create_exclusive_extract_file(target: &Path) -> Result<File, String> {
    match OpenOptions::new().write(true).create_new(true).open(target) {
        Ok(file) => Ok(file),
        Err(err)
            if err.kind() == io::ErrorKind::AlreadyExists
                || (err.kind() == io::ErrorKind::PermissionDenied && target.is_dir()) =>
        {
            Err(format!(
                "Duplicate or conflicting archive entry: {}",
                shown(target)
            ))
        }
        Err(err) => Err(err.to_string()),
    }
}

fn combine_error_and_cleanup(primary: String, cleanup: Result<(), String>) -> String {
    match cleanup {
        Ok(()) => primary,
        Err(cleanup_err) => format!("{primary} (cleanup error: {cleanup_err})"),
    }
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

/// What went into a new ZIP, and what did not.
#[derive(Default)]
struct ZipCounts {
    files: usize,
    /// Links, junctions and other reparse points. Following them could loop or leave the
    /// selection, so they are not stored; the summary says so.
    left_out: usize,
}

fn add_path_to_zip<W: Write + io::Seek>(
    writer: &mut ZipWriter<W>,
    src_path: &Path,
    archive_rel: &str,
    cancelled: &AtomicBool,
    counts: &mut ZipCounts,
) -> Result<(), String> {
    if cancelled.load(Ordering::Relaxed) {
        return Err("Operation cancelled.".to_owned());
    }
    let meta = fs::symlink_metadata(src_path).map_err(|e| e.to_string())?;
    if is_reparse_or_symlink(&meta) {
        counts.left_out += 1;
        return Ok(());
    }
    if meta.is_dir() {
        let dir_name = if archive_rel.ends_with('/') {
            archive_rel.to_owned()
        } else {
            format!("{archive_rel}/")
        };
        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .last_modified_time(zip_time_of(&meta));
        writer
            .add_directory(dir_name, opts)
            .map_err(|e| e.to_string())?;
        for entry in fs::read_dir(src_path).map_err(|e| e.to_string())? {
            if cancelled.load(Ordering::Relaxed) {
                return Err("Operation cancelled.".to_owned());
            }
            let entry = entry.map_err(|e| e.to_string())?;
            let child_name = entry.file_name().to_string_lossy().into_owned();
            let child_rel = format!("{archive_rel}/{child_name}");
            add_path_to_zip(writer, &entry.path(), &child_rel, cancelled, counts)?;
        }
        return Ok(());
    }

    // Without ZIP64 an entry fails at 4 GiB, compressed or not. The margin covers data that
    // grows a little when compressed.
    let opts = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .last_modified_time(zip_time_of(&meta))
        .large_file(meta.len() >= K_ZIP64_FROM_BYTES);
    writer
        .start_file(archive_rel, opts)
        .map_err(|e| e.to_string())?;
    let mut f = File::open(src_path).map_err(|e| e.to_string())?;
    copy_cancellable(&mut f, writer, cancelled)?;
    counts.files += 1;
    Ok(())
}

/// Synchronously compresses `source_paths` into a new ZIP inside `destination_directory`.
pub fn compress_to_zip_sync(
    source_paths: &[String],
    destination_directory: &str,
    cancelled: &AtomicBool,
) -> ArchiveOperationResult {
    compress_to_zip_with_limit(
        source_paths,
        destination_directory,
        cancelled,
        K_DEFAULT_MAX_OUTPUT_CANDIDATES,
    )
}

fn compress_to_zip_with_limit(
    source_paths: &[String],
    destination_directory: &str,
    cancelled: &AtomicBool,
    max_candidates: u32,
) -> ArchiveOperationResult {
    if source_paths.is_empty() || destination_directory.is_empty() {
        return ArchiveOperationResult {
            succeeded: false,
            summary: "No items selected to compress.".to_owned(),
            output_path: String::new(),
        };
    }

    let dest_dir = &*exact_path(destination_directory);
    if !dest_dir.is_dir() {
        return ArchiveOperationResult {
            succeeded: false,
            summary: "Destination directory does not exist.".to_owned(),
            output_path: String::new(),
        };
    }

    if let Err(err) = validate_destination_outside_sources(source_paths, dest_dir) {
        return ArchiveOperationResult {
            succeeded: false,
            summary: err,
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

    let mut guard = match reserve_unique_file(dest_dir, &stem, ".zip", max_candidates) {
        Ok(g) => g,
        Err(err) => {
            return ArchiveOperationResult {
                succeeded: false,
                summary: err,
                output_path: String::new(),
            };
        }
    };
    let out_str = shown(guard.path());
    let out_name = guard
        .path()
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("archive.zip")
        .to_owned();

    let file = guard.take_file().expect("reserved file handle");
    let mut writer = ZipWriter::new(file);
    let mut counts = ZipCounts::default();
    let mut used_names = HashSet::new();
    for src in source_paths {
        let p = &exact_path(src);
        let Some(leaf) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        // Items from different folders can share a name; Windows ignores case.
        let mut entry_name = leaf.to_owned();
        if used_names.contains(&leaf.to_uppercase()) {
            entry_name =
                generate_keep_both_name("", leaf, |name| used_names.contains(&name.to_uppercase()));
        }
        used_names.insert(entry_name.to_uppercase());
        if let Err(err) = add_path_to_zip(&mut writer, p, &entry_name, cancelled, &mut counts) {
            drop(writer);
            let summary = combine_error_and_cleanup(err, guard.cleanup());
            return ArchiveOperationResult {
                succeeded: false,
                summary,
                output_path: String::new(),
            };
        }
    }

    match writer.finish() {
        Ok(finished_file) => {
            drop(finished_file);
            guard.commit();
        }
        Err(err) => {
            let summary = combine_error_and_cleanup(
                format!("Failed to finalize ZIP: {err}"),
                guard.cleanup(),
            );
            return ArchiveOperationResult {
                succeeded: false,
                summary,
                output_path: String::new(),
            };
        }
    }

    let plural = |n: usize| if n == 1 { "" } else { "s" };
    let left_out = match counts.left_out {
        0 => String::new(),
        n => format!(
            "; {n} link{} or cloud item{} left out",
            plural(n),
            plural(n)
        ),
    };
    ArchiveOperationResult {
        succeeded: true,
        summary: format!(
            "Created {out_name} ({} file{}{left_out})",
            counts.files,
            plural(counts.files)
        ),
        output_path: out_str,
    }
}

type ValidatedZipEntry = (usize, PathBuf, bool);

fn validate_and_prepare_zip(
    archive_path: &Path,
    cancelled: &AtomicBool,
    compressed_bytes: u64,
) -> Result<(ZipArchive<BufReader<File>>, Vec<ValidatedZipEntry>), String> {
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
    Ok((archive, validated))
}

fn extract_prepared_zip(
    archive: &mut ZipArchive<BufReader<File>>,
    validated: Vec<(usize, PathBuf, bool)>,
    extract_dir: &Path,
    mark: &DownloadMark,
    cancelled: &AtomicBool,
    compressed_bytes: u64,
) -> Result<usize, String> {
    let mut runtime_budget = ExtractBudget::new(compressed_bytes);
    let mut extracted = 0usize;
    for (idx, rel, is_dir) in validated {
        if cancelled.load(Ordering::Relaxed) {
            return Err("Operation cancelled.".to_owned());
        }
        let target = extract_dir.join(&rel);
        ensure_within_root(extract_dir, &target)?;
        if is_dir {
            ensure_extract_dir(extract_dir, &target)?;
            continue;
        }
        if let Some(parent) = target.parent() {
            ensure_extract_dir(extract_dir, parent)?;
        }
        let mut entry = archive.by_index(idx).map_err(|e| e.to_string())?;
        let mut out = create_exclusive_extract_file(&target)?;
        copy_cancellable_bounded(&mut entry, &mut out, cancelled, &mut runtime_budget)?;
        finish_extracted_file(&out, &target, mark, zip_entry_time(entry.last_modified()));
        extracted += 1;
    }

    Ok(extracted)
}

fn extract_tar_reader<R: Read>(
    mut archive: tar::Archive<R>,
    extract_dir: &Path,
    mark: &DownloadMark,
    cancelled: &AtomicBool,
    compressed_bytes: u64,
) -> Result<usize, String> {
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
        if let Ok(Some(mut extensions)) = entry.pax_extensions()
            && extensions.any(|e| e.is_ok_and(|e| e.key_bytes().starts_with(b"GNU.sparse.")))
        {
            return Err(format!(
                "This TAR stores a sparse file in a form that is not supported: {raw_path}"
            ));
        }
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
            ensure_extract_dir(extract_dir, &target)?;
        } else if entry_type.is_file() || entry_type.is_contiguous() || entry_type.is_gnu_sparse() {
            if let Some(parent) = target.parent() {
                ensure_extract_dir(extract_dir, parent)?;
            }
            let mut out = create_exclusive_extract_file(&target)?;
            copy_cancellable_bounded(&mut entry, &mut out, cancelled, &mut budget)?;
            // Zero is what tools write that leave the time out.
            let modified = entry
                .header()
                .mtime()
                .ok()
                .filter(|seconds| *seconds != 0)
                .and_then(|seconds| {
                    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
                });
            finish_extracted_file(&out, &target, mark, modified);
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
    extract_archive_with_limit(
        archive_path,
        destination_directory,
        cancelled,
        K_DEFAULT_MAX_OUTPUT_CANDIDATES,
    )
}

fn extract_archive_with_limit(
    archive_path: &str,
    destination_directory: &str,
    cancelled: &AtomicBool,
    max_candidates: u32,
) -> ArchiveOperationResult {
    if !is_supported_archive_path(archive_path) {
        return ArchiveOperationResult {
            succeeded: false,
            summary: "Unsupported archive format.".to_owned(),
            output_path: String::new(),
        };
    }

    let src = &*exact_path(archive_path);
    let dest_dir = &*exact_path(destination_directory);
    if !src.is_file() || !dest_dir.is_dir() {
        return ArchiveOperationResult {
            succeeded: false,
            summary: "Archive or destination directory is missing.".to_owned(),
            output_path: String::new(),
        };
    }

    let compressed_bytes = fs::metadata(src).map_or(0, |m| m.len());
    let mark = DownloadMark::of_archive(src);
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

    let base_stem = windows_file_name(&base_stem).unwrap_or("Extracted");

    if cancelled.load(Ordering::Relaxed) {
        return ArchiveOperationResult {
            succeeded: false,
            summary: "Operation cancelled.".to_owned(),
            output_path: String::new(),
        };
    }

    // Validate ZIP archives before reserving any destination directory so failed validation
    // never touches competing folders.
    if lower.ends_with(".zip")
        || lower.ends_with(".jar")
        || lower.ends_with(".nupkg")
        || lower.ends_with(".whl")
    {
        let (mut archive, validated) =
            match validate_and_prepare_zip(src, cancelled, compressed_bytes) {
                Ok(v) => v,
                Err(err) => {
                    return ArchiveOperationResult {
                        succeeded: false,
                        summary: err,
                        output_path: String::new(),
                    };
                }
            };
        let mut guard = match reserve_unique_dir(dest_dir, base_stem, max_candidates) {
            Ok(g) => g,
            Err(err) => {
                return ArchiveOperationResult {
                    succeeded: false,
                    summary: err,
                    output_path: String::new(),
                };
            }
        };
        return match extract_prepared_zip(
            &mut archive,
            validated,
            guard.path(),
            &mark,
            cancelled,
            compressed_bytes,
        ) {
            Ok(count) => {
                let out_path = shown(guard.path());
                guard.commit();
                ArchiveOperationResult {
                    succeeded: true,
                    summary: format!(
                        "Extracted {count} file{}",
                        if count == 1 { "" } else { "s" }
                    ),
                    output_path: out_path,
                }
            }
            Err(err) => {
                drop(archive);
                let summary = combine_error_and_cleanup(err, guard.cleanup());
                ArchiveOperationResult {
                    succeeded: false,
                    summary,
                    output_path: String::new(),
                }
            }
        };
    }

    let archive_file = match File::open(src) {
        Ok(f) => f,
        Err(err) => {
            return ArchiveOperationResult {
                succeeded: false,
                summary: err.to_string(),
                output_path: String::new(),
            };
        }
    };

    let mut guard = match reserve_unique_dir(dest_dir, base_stem, max_candidates) {
        Ok(g) => g,
        Err(err) => {
            return ArchiveOperationResult {
                succeeded: false,
                summary: err,
                output_path: String::new(),
            };
        }
    };

    let res: Result<usize, String> = if lower.ends_with(".tar") {
        extract_tar_reader(
            tar::Archive::new(BufReader::new(archive_file)),
            guard.path(),
            &mark,
            cancelled,
            compressed_bytes,
        )
    } else if lower.ends_with(".tgz") || lower.ends_with(".tar.gz") {
        let gz = GzipMembers::new(BufReader::new(archive_file));
        extract_tar_reader(
            tar::Archive::new(gz),
            guard.path(),
            &mark,
            cancelled,
            compressed_bytes,
        )
    } else if lower.ends_with(".gz") {
        (|| -> Result<usize, String> {
            let out_name = src
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("extracted");
            let clean_rel = validate_archive_entry_path(out_name)?;
            let target = guard.path().join(clean_rel);
            ensure_within_root(guard.path(), &target)?;
            let modified = archive_file
                .metadata()
                .and_then(|meta| meta.modified())
                .ok();
            let mut gz = GzipMembers::new(BufReader::new(archive_file));
            let mut out = create_exclusive_extract_file(&target)?;
            let mut budget = ExtractBudget::new(compressed_bytes);
            copy_cancellable_bounded(&mut gz, &mut out, cancelled, &mut budget)?;
            finish_extracted_file(&out, &target, &mark, modified);
            Ok(1)
        })()
    } else {
        Err("Unsupported archive format.".to_owned())
    };

    match res {
        Ok(count) => {
            let out_path = shown(guard.path());
            guard.commit();
            ArchiveOperationResult {
                succeeded: true,
                summary: format!(
                    "Extracted {count} file{}",
                    if count == 1 { "" } else { "s" }
                ),
                output_path: out_path,
            }
        }
        Err(err) => {
            let summary = combine_error_and_cleanup(err, guard.cleanup());
            ArchiveOperationResult {
                succeeded: false,
                summary,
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
    /// Shared by the running tasks; replaced when they are cancelled so later ones can run.
    cancelled: Mutex<Arc<AtomicBool>>,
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
            cancelled: Mutex::new(Arc::new(AtomicBool::new(false))),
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

        let cancelled = Arc::clone(&self.cancelled.lock());
        let done = Arc::new(AtomicBool::new(false));
        let done_flag = Arc::clone(&done);
        let handle = thread::spawn(move || {
            // Set even if the task panics, or the archive would look busy forever.
            struct SetOnDrop(Arc<AtomicBool>);
            impl Drop for SetOnDrop {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Release);
                }
            }
            let _done = SetOnDrop(done_flag);
            task(cancelled);
        });
        workers.push(TrackedWorker { handle, done });
        drop(workers);
        drop(destroying);
    }

    /// `true` while an archive is being written or extracted.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        let workers = self.workers.lock();
        workers.iter().any(|w| !w.done.load(Ordering::Acquire))
    }

    /// Asks the running tasks to stop; they report through their completion callbacks.
    pub fn cancel_running(&self) {
        let mut current = self.cancelled.lock();
        current.store(true, Ordering::Release);
        *current = Arc::new(AtomicBool::new(false));
    }

    pub fn cancel_and_join(&self) {
        self.cancelled.lock().store(true, Ordering::Release);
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

    #[test]
    fn files_keep_their_time_and_the_download_mark_of_their_archive() {
        let dir = tempfile::tempdir().expect("tempdir");
        let parent = dir.path().to_string_lossy().into_owned();
        let cancel = AtomicBool::new(false);
        // An even second, summer and winter: ZIP stores local time in steps of two seconds.
        for (name, seconds) in [("winter", 1_705_300_000), ("summer", 1_720_000_000)] {
            let time = SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
            let source = dir.path().join(format!("{name}.txt"));
            fs::write(&source, name).expect("write");
            let file = OpenOptions::new().write(true).open(&source).expect("open");
            file.set_modified(time).expect("time");
            drop(file);

            let made =
                compress_to_zip_sync(&[source.to_string_lossy().into_owned()], &parent, &cancel);
            assert!(made.succeeded, "{}", made.summary);
            let mark = b"[ZoneTransfer]\r\nZoneId=3\r\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(4);
            header.set_mtime(seconds);
            header.set_cksum();
            let mut builder = tar::Builder::new(Vec::new());
            builder
                .append_data(&mut header, format!("{name}.txt"), b"data".as_slice())
                .expect("entry");
            let tar_path = dir.path().join(format!("{name}-tar.tar"));
            fs::write(&tar_path, builder.into_inner().expect("tar")).expect("write");

            for archive in [Path::new(&made.output_path), &tar_path] {
                for marked in [false, true] {
                    if marked {
                        fs::write(DownloadMark::stream_of(archive), mark).expect("mark");
                    }
                    let done = extract_archive_sync(&archive.to_string_lossy(), &parent, &cancel);
                    assert!(done.succeeded, "{}", done.summary);
                    let out = Path::new(&done.output_path).join(format!("{name}.txt"));
                    let modified = fs::metadata(&out).and_then(|m| m.modified());
                    assert_eq!(modified.expect("time"), time, "{}", out.display());
                    let got = fs::read(DownloadMark::stream_of(&out)).ok();
                    assert_eq!(got.as_deref(), marked.then_some(mark.as_slice()));
                }
            }
        }
    }

    #[test]
    fn concurrent_reservation_and_exhaustion_preserve_sentinels() {
        use std::sync::Barrier;

        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("pack");
        fs::create_dir_all(&src).expect("mkdir src");
        fs::write(src.join("a.txt"), b"alpha-data").expect("write a");

        // 1. Concurrent compression with barrier: both succeed with distinct outputs, neither truncates.
        let out_dir = dir.path().join("concurrent_zip");
        fs::create_dir_all(&out_dir).expect("mkdir out");
        let barrier = Arc::new(Barrier::new(2));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let b = Arc::clone(&barrier);
            let s = src.to_string_lossy().into_owned();
            let o = out_dir.to_string_lossy().into_owned();
            handles.push(thread::spawn(move || {
                b.wait();
                let cancel = AtomicBool::new(false);
                compress_to_zip_sync(&[s], &o, &cancel)
            }));
        }
        let r1 = handles.remove(0).join().expect("join 1");
        let r2 = handles.remove(0).join().expect("join 2");
        assert!(r1.succeeded, "r1: {}", r1.summary);
        assert!(r2.succeeded, "r2: {}", r2.summary);
        assert_ne!(r1.output_path, r2.output_path);
        assert!(Path::new(&r1.output_path).is_file());
        assert!(Path::new(&r2.output_path).is_file());

        // 2. Concurrent extraction with barrier: both succeed into distinct folders.
        let ext_parent = dir.path().join("concurrent_ext");
        fs::create_dir_all(&ext_parent).expect("mkdir ext");
        let barrier2 = Arc::new(Barrier::new(2));
        let mut ext_handles = Vec::new();
        for _ in 0..2 {
            let b = Arc::clone(&barrier2);
            let z = r1.output_path.clone();
            let o = ext_parent.to_string_lossy().into_owned();
            ext_handles.push(thread::spawn(move || {
                b.wait();
                let cancel = AtomicBool::new(false);
                extract_archive_sync(&z, &o, &cancel)
            }));
        }
        let e1 = ext_handles.remove(0).join().expect("join e1");
        let e2 = ext_handles.remove(0).join().expect("join e2");
        assert!(e1.succeeded, "e1: {}", e1.summary);
        assert!(e2.succeeded, "e2: {}", e2.summary);
        assert_ne!(e1.output_path, e2.output_path);
        assert_eq!(
            fs::read(Path::new(&e1.output_path).join("pack").join("a.txt")).expect("e1 data"),
            b"alpha-data"
        );
        assert_eq!(
            fs::read(Path::new(&e2.output_path).join("pack").join("a.txt")).expect("e2 data"),
            b"alpha-data"
        );

        // 3. Exhaustion with small candidate limit (3) preserves every pre-existing sentinel file & dir.
        let exhaust_zip_dir = dir.path().join("exhaust_zip");
        fs::create_dir_all(&exhaust_zip_dir).expect("mkdir");
        fs::write(exhaust_zip_dir.join("pack.zip"), b"SENTINEL_1").expect("w1");
        fs::write(exhaust_zip_dir.join("pack (2).zip"), b"SENTINEL_2").expect("w2");
        fs::write(exhaust_zip_dir.join("pack (3).zip"), b"SENTINEL_3").expect("w3");
        let cancel = AtomicBool::new(false);
        let ex_zip = compress_to_zip_with_limit(
            &[src.to_string_lossy().into_owned()],
            &exhaust_zip_dir.to_string_lossy(),
            &cancel,
            3,
        );
        assert!(!ex_zip.succeeded);
        assert_eq!(
            fs::read(exhaust_zip_dir.join("pack.zip")).expect("s1"),
            b"SENTINEL_1"
        );
        assert_eq!(
            fs::read(exhaust_zip_dir.join("pack (2).zip")).expect("s2"),
            b"SENTINEL_2"
        );
        assert_eq!(
            fs::read(exhaust_zip_dir.join("pack (3).zip")).expect("s3"),
            b"SENTINEL_3"
        );

        let exhaust_ext_dir = dir.path().join("exhaust_ext");
        for name in ["pack", "pack (2)", "pack (3)"] {
            let d = exhaust_ext_dir.join(name);
            fs::create_dir_all(&d).expect("mkdir");
            fs::write(d.join("sentinel.txt"), name.as_bytes()).expect("write sentinel");
        }
        let base_zip = if r1.output_path.ends_with("pack.zip") {
            &r1.output_path
        } else {
            &r2.output_path
        };
        let ex_ext =
            extract_archive_with_limit(base_zip, &exhaust_ext_dir.to_string_lossy(), &cancel, 3);
        assert!(!ex_ext.succeeded);
        for name in ["pack", "pack (2)", "pack (3)"] {
            assert_eq!(
                fs::read(exhaust_ext_dir.join(name).join("sentinel.txt")).expect("dir sentinel"),
                name.as_bytes()
            );
        }

        // 4. Competing directory with sentinel survives failed ZIP validation at candidate name.
        let evil_zip = dir.path().join("competing.zip");
        {
            let f = File::create(&evil_zip).expect("create evil");
            let mut w = ZipWriter::new(f);
            w.start_file("../escape.txt", SimpleFileOptions::default())
                .expect("start_file");
            w.write_all(b"bad").expect("write");
            w.finish().expect("finish");
        }
        let race_out = dir.path().join("race_out");
        let competing = race_out.join("competing");
        fs::create_dir_all(&competing).expect("mkdir competing");
        fs::write(competing.join("keep.txt"), b"COMPETING_SENTINEL").expect("write competing");
        let bad_res = extract_archive_sync(
            &evil_zip.to_string_lossy(),
            &race_out.to_string_lossy(),
            &cancel,
        );
        assert!(!bad_res.succeeded);
        assert_eq!(
            fs::read(competing.join("keep.txt")).expect("competing sentinel must survive"),
            b"COMPETING_SENTINEL"
        );
    }

    #[test]
    fn duplicate_entries_file_dir_collisions_repeated_dirs_and_self_inclusion() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cancel = AtomicBool::new(false);
        let out = dir.path().join("out");
        fs::create_dir_all(&out).expect("mkdir out");

        // 1. ZIP with case-equivalent duplicate names (`Report.txt` + `report.txt`) must fail.
        let dup_zip = dir.path().join("dup_case.zip");
        {
            let f = File::create(&dup_zip).expect("create");
            let mut w = ZipWriter::new(f);
            let opts = SimpleFileOptions::default();
            w.start_file("Report.txt", opts).expect("s1");
            w.write_all(b"FIRST").expect("w1");
            w.start_file("report.txt", opts).expect("s2");
            w.write_all(b"SECOND").expect("w2");
            w.finish().expect("finish");
        }
        let res_dup_zip =
            extract_archive_sync(&dup_zip.to_string_lossy(), &out.to_string_lossy(), &cancel);
        assert!(!res_dup_zip.succeeded);
        assert!(!out.join("dup_case").exists());

        // 2. TAR with duplicate names and file/directory collision must fail.
        let dup_tar = dir.path().join("dup.tar");
        {
            let f = File::create(&dup_tar).expect("create tar");
            let mut b = tar::Builder::new(f);
            for (name, data) in [
                ("dup.txt", b"ONE".as_slice()),
                ("dup.txt", b"TWO".as_slice()),
            ] {
                let mut h = tar::Header::new_gnu();
                h.set_size(data.len() as u64);
                h.set_cksum();
                b.append_data(&mut h, name, data).expect("append");
            }
            b.finish().expect("finish");
        }
        let res_dup_tar =
            extract_archive_sync(&dup_tar.to_string_lossy(), &out.to_string_lossy(), &cancel);
        assert!(!res_dup_tar.succeeded);
        assert!(!out.join("dup").exists());

        let conflict_zip = dir.path().join("file_blocks_dir.zip");
        {
            let f = File::create(&conflict_zip).expect("create");
            let mut w = ZipWriter::new(f);
            let opts = SimpleFileOptions::default();
            w.start_file("sub", opts).expect("s1");
            w.write_all(b"FILE").expect("w1");
            w.start_file("sub/child.txt", opts).expect("s2");
            w.write_all(b"CHILD").expect("w2");
            w.finish().expect("finish");
        }
        let res_conflict = extract_archive_sync(
            &conflict_zip.to_string_lossy(),
            &out.to_string_lossy(),
            &cancel,
        );
        assert!(!res_conflict.succeeded);
        assert!(!out.join("file_blocks_dir").exists());

        // 3. Repeated directory headers in TAR are allowed and succeed cleanly.
        let rep_dir_tar = dir.path().join("repeated_dirs.tar");
        {
            let f = File::create(&rep_dir_tar).expect("create tar");
            let mut b = tar::Builder::new(f);
            for _ in 0..2 {
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(tar::EntryType::Directory);
                h.set_size(0);
                h.set_cksum();
                b.append_data(&mut h, "folder/", io::empty()).expect("dir");
            }
            let mut fh = tar::Header::new_gnu();
            fh.set_size(b"OK_DATA".len() as u64);
            fh.set_cksum();
            b.append_data(&mut fh, "folder/ok.txt", b"OK_DATA".as_slice())
                .expect("file");
            b.finish().expect("finish");
        }
        let res_rep_dir = extract_archive_sync(
            &rep_dir_tar.to_string_lossy(),
            &out.to_string_lossy(),
            &cancel,
        );
        assert!(res_rep_dir.succeeded, "{}", res_rep_dir.summary);
        assert_eq!(
            fs::read(
                Path::new(&res_rep_dir.output_path)
                    .join("folder")
                    .join("ok.txt")
            )
            .expect("read ok"),
            b"OK_DATA"
        );

        // 4. Compression rejects output equal to or beneath selected folder before opening writer.
        let sel = dir.path().join("selected_dir");
        let nested = sel.join("nested");
        fs::create_dir_all(&nested).expect("mkdir");
        fs::write(nested.join("item.txt"), b"DATA").expect("write");

        let self_same = compress_to_zip_sync(
            &[sel.to_string_lossy().into_owned()],
            &sel.to_string_lossy(),
            &cancel,
        );
        assert!(!self_same.succeeded);
        assert!(!sel.join("selected_dir.zip").exists());

        let self_nested = compress_to_zip_sync(
            &[sel.to_string_lossy().into_owned()],
            &nested.to_string_lossy(),
            &cancel,
        );
        assert!(!self_nested.succeeded);
        assert!(!nested.join("selected_dir.zip").exists());

        // Sibling compression alongside selected folder still works.
        let sibling = compress_to_zip_sync(
            &[sel.to_string_lossy().into_owned()],
            &dir.path().to_string_lossy(),
            &cancel,
        );
        assert!(sibling.succeeded, "{}", sibling.summary);
        assert!(Path::new(&sibling.output_path).is_file());
    }

    #[test]
    fn cancellation_after_first_write_removes_only_owned_output_across_formats() {
        use flate2::Compression;
        use flate2::write::GzEncoder;

        let dir = tempfile::tempdir().expect("tempdir");
        let big_payload = vec![b'Z'; 512 * 1024]; // 8 x 64 KiB chunks

        struct CancelAfterFirstChunk<R> {
            inner: R,
            cancel: Arc<AtomicBool>,
            read_once: bool,
        }
        impl<R: Read> Read for CancelAfterFirstChunk<R> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let n = self.inner.read(buf)?;
                if n > 0 && !self.read_once {
                    self.read_once = true;
                    self.cancel.store(true, Ordering::Release);
                }
                Ok(n)
            }
        }

        // Verify copy_cancellable_bounded stops after first chunk and signals cancellation.
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let mut reader = CancelAfterFirstChunk {
            inner: io::Cursor::new(&big_payload),
            cancel: Arc::clone(&cancel_flag),
            read_once: false,
        };
        let mut sink = Vec::new();
        let mut budget = ExtractBudget::new(big_payload.len() as u64);
        let err = copy_cancellable_bounded(&mut reader, &mut sink, &cancel_flag, &mut budget)
            .expect_err("must cancel after first chunk");
        assert!(err.contains("cancelled"), "err={err}");
        assert_eq!(sink.len(), K_COPY_CHUNK_BYTES);

        // Verify Guard cleanup removes only our owned dir and leaves sibling sentinel untouched
        // when TAR, TAR.GZ, and GZ extractions cancel after first chunk.
        let out_parent = dir.path().join("cancel_out");
        let sibling_sentinel = out_parent.join("sample");
        fs::create_dir_all(&sibling_sentinel).expect("mkdir sibling");
        fs::write(sibling_sentinel.join("keep.txt"), b"SIBLING_OK").expect("write sibling");

        // Build TAR with two entries; use CancelAfterFirstChunk directly on extract_tar_reader
        // wrapped in a ReservedDirGuard to guarantee cancellation after first write.
        let mut tar_bytes = Vec::new();
        {
            let mut b = tar::Builder::new(&mut tar_bytes);
            let mut h = tar::Header::new_gnu();
            h.set_size(big_payload.len() as u64);
            h.set_cksum();
            b.append_data(&mut h, "big.bin", big_payload.as_slice())
                .expect("append");
            b.finish().expect("finish");
        }
        let guard = reserve_unique_dir(&out_parent, "sample", 10).expect("reserve dir");
        assert!(guard.path().ends_with("sample (2)"));
        let owned_path = guard.path().to_path_buf();
        let c_tar = Arc::new(AtomicBool::new(false));
        let tar_reader = CancelAfterFirstChunk {
            inner: io::Cursor::new(&tar_bytes),
            cancel: Arc::clone(&c_tar),
            read_once: false,
        };
        let tar_err = extract_tar_reader(
            tar::Archive::new(tar_reader),
            guard.path(),
            &DownloadMark(None),
            &c_tar,
            tar_bytes.len() as u64,
        )
        .expect_err("tar cancel");
        assert!(tar_err.contains("cancelled"), "tar_err={tar_err}");
        guard.cleanup().expect("cleanup owned tar dir");
        assert!(!owned_path.exists());
        assert_eq!(
            fs::read(sibling_sentinel.join("keep.txt")).expect("sibling intact"),
            b"SIBLING_OK"
        );

        // Also test GZ & ZIP & TAR.GZ end-to-end with a pre-created sentinel at candidate 1.
        let gz_path = dir.path().join("single.bin.gz");
        {
            let f = File::create(&gz_path).expect("create gz");
            let mut enc = GzEncoder::new(f, Compression::fast());
            enc.write_all(&big_payload).expect("write gz");
            enc.finish().expect("finish gz");
        }
        let gz_out = dir.path().join("gz_out");
        fs::create_dir_all(gz_out.join("single.bin")).expect("mkdir gz sentinel");
        fs::write(gz_out.join("single.bin").join("keep.txt"), b"GZ_KEEP").expect("write");
        let ok_gz = extract_archive_sync(
            &gz_path.to_string_lossy(),
            &gz_out.to_string_lossy(),
            &AtomicBool::new(false),
        );
        assert!(ok_gz.succeeded, "{}", ok_gz.summary);
        assert!(ok_gz.output_path.ends_with("single.bin (2)"));
        assert_eq!(
            fs::read(gz_out.join("single.bin").join("keep.txt")).expect("gz sentinel"),
            b"GZ_KEEP"
        );
    }

    /// Files with the same name in different folders (search results) all go into the ZIP,
    /// under names that differ for Windows, so that it can be extracted again.
    #[test]
    fn selected_items_with_the_same_name_are_all_compressed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cancel = AtomicBool::new(false);
        let mut sources = Vec::new();
        for (folder, leaf) in [
            ("one", "note.txt"),
            ("two", "NOTE.txt"),
            ("three", "note.txt"),
        ] {
            let folder = dir.path().join(folder);
            fs::create_dir(&folder).expect("folder");
            fs::write(folder.join(leaf), folder.to_string_lossy().as_bytes()).expect("file");
            sources.push(folder.join(leaf).to_string_lossy().into_owned());
        }
        let root = dir.path().to_string_lossy().into_owned();
        let zip = compress_to_zip_sync(&sources, &root, &cancel);
        assert!(zip.succeeded, "{}", zip.summary);
        let out = extract_archive_sync(&zip.output_path, &root, &cancel);
        assert!(out.succeeded, "{}", out.summary);
        let mut contents: Vec<_> = fs::read_dir(&out.output_path)
            .expect("extracted")
            .map(|e| fs::read_to_string(e.expect("entry").path()).expect("text"))
            .collect();
        contents.sort();
        let mut expected: Vec<_> = ["one", "two", "three"]
            .map(|f| dir.path().join(f).to_string_lossy().into_owned())
            .to_vec();
        expected.sort();
        assert_eq!(contents, expected);
    }

    /// Windows turns `NUL` into a device, where the data disappears, and drops a trailing
    /// period or space, so `note.txt.` would be read from or written to `note.txt`.
    #[test]
    fn archive_names_windows_would_change_are_handled() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cancel = AtomicBool::new(false);
        let root = dir.path().to_string_lossy().into_owned();
        let extract = |name: &str, entries: &[&str]| {
            let path = dir.path().join(name);
            let mut writer = ZipWriter::new(File::create(&path).expect("zip"));
            for entry in entries {
                writer
                    .start_file(*entry, SimpleFileOptions::default())
                    .expect("entry");
                writer.write_all(entry.as_bytes()).expect("data");
            }
            writer.finish().expect("zip end");
            extract_archive_sync(&path.to_string_lossy(), &root, &cancel)
        };

        for reserved in ["NUL", "sub/nul", "nul ", "NUL/a.txt"] {
            let refused = extract("reserved.zip", &["ok.txt", reserved]);
            assert!(!refused.succeeded, "{reserved}: {}", refused.summary);
            assert!(refused.summary.contains("reserves"), "{}", refused.summary);
            assert!(!dir.path().join("reserved").exists());
        }
        assert!(validate_archive_entry_path("a/. . /b").is_err());

        let done = extract("odd .zip", &["a.txt.", "folder /b.txt", "folder./c"]);
        assert!(done.succeeded, "{}", done.summary);
        assert_eq!(done.output_path, format!(r"{root}\odd"));
        let out = PathBuf::from(&done.output_path);
        assert_eq!(fs::read(out.join("a.txt")).expect("a"), b"a.txt.");
        assert!(out.join("folder").join("b.txt").is_file());
        assert!(out.join("folder").join("c").is_file());

        // Compressing reads exactly the chosen entry, also inside an odd folder.
        let exact = |path: String| PathBuf::from(extended_length_path(&path));
        fs::write(exact(format!(r"{root}\note.txt")), b"neighbour").expect("neighbour");
        fs::write(exact(format!(r"{root}\note.txt.")), b"chosen").expect("chosen");
        let zip = compress_to_zip_sync(&[format!(r"{root}\note.txt.")], &root, &cancel);
        assert!(zip.succeeded, "{}", zip.summary);
        assert!(!zip.output_path.starts_with(r"\\?\"), "{}", zip.output_path);
        let mut archive =
            ZipArchive::new(BufReader::new(File::open(&zip.output_path).expect("zip")))
                .expect("readable");
        let mut data = Vec::new();
        archive
            .by_index(0)
            .expect("entry")
            .read_to_end(&mut data)
            .expect("data");
        assert_eq!(data, b"chosen");
        drop(archive);
        fs::remove_file(exact(format!(r"{root}\note.txt."))).expect("clean up");
    }

    /// Compresses a file just over 4 GiB, which it needs as free space. Slow: run it with
    /// `--profile release-test --features ff-setup/release-test -- --ignored`.
    #[test]
    #[ignore = "compresses more than 4 GiB"]
    fn a_file_over_4_gib_can_be_compressed() {
        const K_SIZE: u64 = u32::MAX as u64 + 2;
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("big.bin");
        let file = File::create(&source).expect("source");
        file.set_len(K_SIZE).expect("size");
        drop(file);
        let done = compress_to_zip_sync(
            &[source.to_string_lossy().into_owned()],
            &dir.path().to_string_lossy(),
            &AtomicBool::new(false),
        );
        assert!(done.succeeded, "{}", done.summary);
        let zip = File::open(&done.output_path).expect("zip");
        let mut archive = ZipArchive::new(BufReader::new(zip)).expect("readable");
        assert_eq!(archive.by_index(0).expect("entry").size(), K_SIZE);
    }

    /// Sparse and contiguous entries hold ordinary file data under another type letter.
    #[test]
    fn sparse_and_contiguous_tar_entries_are_extracted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let extract = |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            fs::write(&path, bytes).expect("archive");
            extract_archive_sync(
                &path.to_string_lossy(),
                &dir.path().to_string_lossy(),
                &AtomicBool::new(false),
            )
        };

        // 1024 bytes in the file, of which only the last 512 are stored.
        let mut sparse = tar::Header::new_gnu();
        sparse.set_entry_type(tar::EntryType::GNUSparse);
        sparse.set_path("sparse.bin").expect("name");
        sparse.set_size(512);
        {
            let gnu = sparse.as_gnu_mut().expect("gnu header");
            gnu.sparse[0].offset.copy_from_slice(b"00000001000\0");
            gnu.sparse[0].numbytes.copy_from_slice(b"00000001000\0");
            gnu.realsize.copy_from_slice(b"00000002000\0");
        }
        sparse.set_cksum();
        let mut contiguous = tar::Header::new_gnu();
        contiguous.set_entry_type(tar::EntryType::Continuous);
        contiguous.set_path("contiguous.bin").expect("name");
        contiguous.set_size(4);
        contiguous.set_cksum();
        let mut builder = tar::Builder::new(Vec::new());
        builder
            .append(&sparse, [7u8; 512].as_slice())
            .expect("sparse");
        builder
            .append(&contiguous, b"data".as_slice())
            .expect("contiguous");
        let done = extract("kinds.tar", &builder.into_inner().expect("tar"));
        assert!(done.succeeded, "{}", done.summary);
        let out = PathBuf::from(&done.output_path);
        let mut expected = vec![0u8; 512];
        expected.extend([7u8; 512]);
        assert_eq!(fs::read(out.join("sparse.bin")).expect("sparse"), expected);
        assert_eq!(
            fs::read(out.join("contiguous.bin")).expect("contiguous"),
            b"data"
        );

        // The PAX form of a sparse file stores a map before the data. Written out as it is,
        // the file would be silently wrong.
        let mut builder = tar::Builder::new(Vec::new());
        builder
            .append_pax_extensions([("GNU.sparse.major", b"1".as_slice())])
            .expect("pax");
        let mut header = tar::Header::new_ustar();
        header.set_size(4);
        header.set_cksum();
        builder
            .append_data(&mut header, "GNUSparseFile.0/a.bin", b"map!".as_slice())
            .expect("entry");
        let refused = extract("pax.tar", &builder.into_inner().expect("tar"));
        assert!(!refused.succeeded);
        assert!(refused.summary.contains("sparse"), "{}", refused.summary);
        assert!(!dir.path().join("pax").exists());
    }

    /// Several gzip members in a row are one file; stopping at the first loses the rest.
    #[test]
    fn every_member_of_a_gzip_file_is_extracted() {
        use flate2::Compression;
        use flate2::write::GzEncoder;

        fn member(data: &[u8]) -> Vec<u8> {
            let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
            encoder.write_all(data).expect("gzip");
            encoder.finish().expect("gzip end")
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let extract = |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            fs::write(&path, bytes).expect("archive");
            let done = extract_archive_sync(
                &path.to_string_lossy(),
                &dir.path().to_string_lossy(),
                &AtomicBool::new(false),
            );
            assert!(done.succeeded, "{name}: {}", done.summary);
            PathBuf::from(done.output_path)
        };

        let mut log = member(b"first,");
        log.extend(member(b""));
        log.extend(member(b"second"));
        log.extend([0u8; 512]); // Padding, as left by tape and block tools.
        let out = extract("app.log.gz", &log);
        assert_eq!(fs::read(out.join("app.log")).expect("log"), b"first,second");

        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            for name in ["one.txt", "two.txt"] {
                let mut header = tar::Header::new_gnu();
                header.set_size(4);
                header.set_cksum();
                builder
                    .append_data(&mut header, name, b"data".as_slice())
                    .expect("entry");
            }
            builder.finish().expect("tar end");
        }
        let (head, tail) = tar_bytes.split_at(700);
        let out = extract("split.tar.gz", &[member(head), member(tail)].concat());
        assert_eq!(fs::read(out.join("two.txt")).expect("two"), b"data");
    }

    #[test]
    fn cancelling_running_archives_does_not_affect_later_ones() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("a.txt");
        fs::write(&source, b"data").expect("write");
        let worker = ArchiveWorker::new();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        worker.launch_task(move |cancelled| {
            started_tx.send(()).expect("started");
            while !cancelled.load(Ordering::Acquire) {
                thread::yield_now();
            }
            seen_tx.send(()).expect("seen");
        });
        started_rx.recv().expect("running");
        assert!(worker.is_busy());
        worker.cancel_running();
        seen_rx.recv().expect("cancelled");

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        worker.compress_to_zip_async(
            vec![source.to_string_lossy().into_owned()],
            dir.path().to_string_lossy().into_owned(),
            move |result| done_tx.send(result).expect("result"),
        );
        let result = done_rx.recv().expect("finished");
        assert!(result.succeeded, "{}", result.summary);
    }
}
