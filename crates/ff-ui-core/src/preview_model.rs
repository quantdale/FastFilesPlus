//! Pure preview domain models: ZIP central-directory parser, text preview
//! 512 KiB / 4000-line / 2 KiB content sniffer & BOM decoder, EXIF orientation
//! transform model, cloud-placeholder attribute mask, and state presentation
//! (`Preview.h/.cpp`).

use crate::ui_theme::RectF;

pub const FILE_ATTRIBUTE_OFFLINE: u32 = 0x0000_1000;
pub const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
pub const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
pub const INVALID_FILE_ATTRIBUTES: u32 = u32::MAX;

pub const K_CLOUD_PLACEHOLDER_ATTRIBUTES: u32 =
    FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS | FILE_ATTRIBUTE_RECALL_ON_OPEN;

pub const K_DEFAULT_TEXT_PREVIEW_BYTES: usize = 256 * 1024;
pub const K_MAX_TEXT_PREVIEW_BYTES: usize = 512 * 1024;
pub const K_TEXT_PREVIEW_LINE_CEILING: usize = 4000;
pub const K_TEXT_SNIFF_SAMPLE_BYTES: usize = 2048;

pub const K_MAX_ZIP_EOCD_TAIL_BYTES: usize = 65_557;
pub const K_MAX_ZIP_CD_BYTES: usize = 2 * 1024 * 1024;
pub const K_MAX_ZIP_ENTRIES_SHOWN: usize = 400;

pub const K_MAX_IMAGE_SOURCE_DIM: u32 = 16_384;
pub const K_MAX_IMAGE_PREVIEW_DIM: u32 = 1600;
pub const K_MAX_IMAGE_PIXEL_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileDescriptor {
    pub path: String,
    pub size_bytes: u64,
    pub allocated_size_bytes: u64,
    pub allocated_size_known: bool,
    pub max_bytes: u64,
    pub attributes: u32,
    pub is_directory: bool,
    pub file_id_low: u64,
    pub file_id_high: u64,
    pub volume_row_id: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MatchResult {
    #[default]
    NoMatch,
    ExtensionMatch,
    ContentSniffMatch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PreviewKind {
    #[default]
    None,
    Text,
    Image,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PreviewState {
    Ready,
    #[default]
    Unsupported,
    TooLarge,
    PermissionDenied,
    Unavailable,
    CloudPlaceholder,
    Loading,
    Disabled,
}

#[must_use]
pub const fn is_cloud_placeholder_attributes(attributes: u32) -> bool {
    attributes != INVALID_FILE_ATTRIBUTES && (attributes & K_CLOUD_PLACEHOLDER_ATTRIBUTES) != 0
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PreviewResult {
    pub kind: PreviewKind,
    pub state: PreviewState,
    pub text: String,
    pub pixels: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub source_width: u32,
    pub source_height: u32,
    pub truncated: bool,
    pub is_archive_listing: bool,
}

#[must_use]
pub fn preview_selection_equivalent(
    left: Option<&FileDescriptor>,
    right: Option<&FileDescriptor>,
) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(l), Some(r)) => {
            l.path == r.path
                && l.size_bytes == r.size_bytes
                && l.is_directory == r.is_directory
                && l.file_id_low == r.file_id_low
                && l.file_id_high == r.file_id_high
                && l.volume_row_id == r.volume_row_id
        }
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewStatePresentation {
    pub title: &'static str,
    pub message: &'static str,
}

#[must_use]
pub const fn resolve_preview_state_presentation(
    state: PreviewState,
) -> Option<PreviewStatePresentation> {
    match state {
        PreviewState::Loading => Some(PreviewStatePresentation {
            title: "Loading preview\u{2026}",
            message: "Reading the selected item.",
        }),
        PreviewState::TooLarge => Some(PreviewStatePresentation {
            title: "Preview too large",
            message: "This item exceeds the configured preview size limit.",
        }),
        PreviewState::PermissionDenied => Some(PreviewStatePresentation {
            title: "Cannot open this item",
            message: "Access to this item was denied.",
        }),
        PreviewState::Unavailable => Some(PreviewStatePresentation {
            title: "Item unavailable",
            message: "The file may have been moved, deleted, or locked by another app.",
        }),
        PreviewState::CloudPlaceholder => Some(PreviewStatePresentation {
            title: "Cloud file (online-only)",
            message: "Cloud file (online-only) \u{2014} open to download",
        }),
        PreviewState::Disabled => Some(PreviewStatePresentation {
            title: "Preview disabled",
            message: "Enable previews in settings to see them here.",
        }),
        PreviewState::Unsupported => Some(PreviewStatePresentation {
            title: "No preview available",
            message: "FastFiles+ cannot display a preview of this file type.",
        }),
        PreviewState::Ready => None,
    }
}

#[must_use]
pub fn compute_letterbox_rect(dest: RectF, width: f32, height: f32) -> RectF {
    let avail_w = (dest.right - dest.left).max(0.0);
    let avail_h = (dest.bottom - dest.top).max(0.0);
    if width <= 0.0 || height <= 0.0 || avail_w <= 0.0 || avail_h <= 0.0 {
        return dest;
    }
    let scale = (avail_w / width).min(avail_h / height);
    let draw_w = width * scale;
    let draw_h = height * scale;
    let left = dest.left + (avail_w - draw_w) * 0.5;
    let top = dest.top + (avail_h - draw_h) * 0.5;
    RectF::new(left, top, left + draw_w, top + draw_h)
}

// ---------------------------------------------------------------------------
// Extension & sniff classification helpers
// ---------------------------------------------------------------------------

#[must_use]
pub fn path_extension_lower(path: &str) -> String {
    let last_slash = path.rfind(['\\', '/']);
    let Some(dot) = path.rfind('.') else {
        return String::new();
    };
    if let Some(slash) = last_slash
        && dot < slash
    {
        return String::new();
    }
    path[dot..].to_ascii_lowercase()
}

#[must_use]
pub fn is_image_preview_extension(path: &str) -> bool {
    matches!(
        path_extension_lower(path).as_str(),
        ".jpg"
            | ".jpeg"
            | ".png"
            | ".bmp"
            | ".gif"
            | ".tiff"
            | ".tif"
            | ".webp"
            | ".ico"
            | ".jfif"
            | ".heic"
            | ".heif"
            | ".avif"
    )
}

#[must_use]
pub fn is_archive_preview_extension(path: &str) -> bool {
    matches!(
        path_extension_lower(path).as_str(),
        ".zip" | ".jar" | ".nupkg" | ".whl"
    )
}

#[must_use]
pub fn is_shell_thumbnail_preview_extension(path: &str) -> bool {
    matches!(
        path_extension_lower(path).as_str(),
        ".pdf"
            | ".mp4"
            | ".mkv"
            | ".avi"
            | ".mov"
            | ".wmv"
            | ".webm"
            | ".docx"
            | ".xlsx"
            | ".pptx"
            | ".psd"
            | ".svg"
            | ".eps"
            | ".ai"
            | ".ttf"
            | ".otf"
            | ".3mf"
            | ".stl"
    )
}

#[must_use]
pub fn is_text_extension_match(path: &str) -> bool {
    let ext = path_extension_lower(path);
    if matches!(
        ext.as_str(),
        ".txt"
            | ".log"
            | ".md"
            | ".markdown"
            | ".json"
            | ".jsonc"
            | ".xml"
            | ".yaml"
            | ".yml"
            | ".toml"
            | ".ini"
            | ".cfg"
            | ".conf"
            | ".csv"
            | ".tsv"
            | ".sql"
            | ".cpp"
            | ".cc"
            | ".cxx"
            | ".c"
            | ".h"
            | ".hpp"
            | ".hh"
            | ".cs"
            | ".py"
            | ".js"
            | ".mjs"
            | ".cjs"
            | ".ts"
            | ".tsx"
            | ".jsx"
            | ".vue"
            | ".svelte"
            | ".rs"
            | ".go"
            | ".java"
            | ".kt"
            | ".rb"
            | ".php"
            | ".html"
            | ".htm"
            | ".css"
            | ".scss"
            | ".less"
            | ".cmake"
            | ".ps1"
            | ".psm1"
            | ".psd1"
            | ".bat"
            | ".cmd"
            | ".sh"
            | ".bash"
            | ".zsh"
            | ".gitignore"
            | ".gitattributes"
            | ".editorconfig"
            | ".env"
            | ".sln"
            | ".vcxproj"
            | ".csproj"
            | ".gradle"
            | ".svg"
            | ".rc"
            | ".manifest"
    ) {
        return true;
    }

    let leaf = match path.rfind(['\\', '/']) {
        Some(pos) => &path[pos + 1..],
        None => path,
    };
    leaf.eq_ignore_ascii_case("Makefile")
        || leaf.eq_ignore_ascii_case("Dockerfile")
        || leaf.eq_ignore_ascii_case("LICENSE")
        || leaf.eq_ignore_ascii_case("README")
        || leaf.eq_ignore_ascii_case("CHANGELOG")
        || leaf.eq_ignore_ascii_case("AUTHORS")
}

#[must_use]
pub fn is_known_binary_extension(path: &str) -> bool {
    matches!(
        path_extension_lower(path).as_str(),
        ".png"
            | ".jpg"
            | ".jpeg"
            | ".gif"
            | ".bmp"
            | ".ico"
            | ".webp"
            | ".tiff"
            | ".tif"
            | ".heic"
            | ".heif"
            | ".avif"
            | ".pdf"
            | ".zip"
            | ".7z"
            | ".rar"
            | ".tar"
            | ".gz"
            | ".exe"
            | ".dll"
            | ".msi"
            | ".pdb"
            | ".obj"
            | ".lib"
            | ".mp4"
            | ".mkv"
            | ".avi"
            | ".mov"
            | ".mp3"
            | ".wav"
            | ".flac"
            | ".db"
            | ".sqlite"
            | ".bin"
    )
}

// ---------------------------------------------------------------------------
// Text preview sniffer, byte budget, BOM decoder & 4000-line truncation
// ---------------------------------------------------------------------------

#[must_use]
pub fn text_preview_byte_budget(max_bytes: u64) -> usize {
    if max_bytes > 0 {
        (max_bytes.min(K_MAX_TEXT_PREVIEW_BYTES as u64)) as usize
    } else {
        K_DEFAULT_TEXT_PREVIEW_BYTES
    }
}

/// Content-sniffs up to 2 KiB of raw file bytes; rejects NUL (`0x00`) and
/// accepts when non-whitespace control bytes (`< 0x09` or `0x0E..=0x1F`)
/// make up `<= 5%` (`suspicious * 20 <= len`).
#[must_use]
pub fn sniff_text_content(sample: &[u8]) -> bool {
    let slice = &sample[..sample.len().min(K_TEXT_SNIFF_SAMPLE_BYTES)];
    if slice.is_empty() {
        return false;
    }
    let mut suspicious = 0usize;
    for &ch in slice {
        if ch == 0 {
            return false;
        }
        if ch < 0x09 || (ch > 0x0D && ch < 0x20) {
            suspicious += 1;
        }
    }
    suspicious * 20 <= slice.len()
}

/// Whether a reparse tag marks a folder kept by a cloud sync engine such as OneDrive
/// (`IO_REPARSE_TAG_CLOUD` and `IO_REPARSE_TAG_CLOUD_1` to `_F`). Unlike a junction or a
/// symbolic link it is a real folder at that place.
#[must_use]
pub const fn is_cloud_folder_tag(reparse_tag: u32) -> bool {
    reparse_tag & 0xFFFF_0FFF == 0x9000_001A
}

/// The part of a line that is worth laying out. Previews neither wrap nor scroll sideways, and
/// this many characters are wider than any window; a file written as one line can have millions.
#[must_use]
pub fn drawable_line_part(line: &str) -> &str {
    const MAX_CHARS: usize = 4096;
    line.char_indices()
        .nth(MAX_CHARS)
        .map_or(line, |(end, _)| &line[..end])
}

fn limit_preview_lines(result: &mut PreviewResult, byte_truncated: bool) {
    let mut lines = 0usize;
    for (idx, ch) in result.text.char_indices() {
        if ch == '\n' {
            lines += 1;
            if lines >= K_TEXT_PREVIEW_LINE_CEILING {
                result.text.truncate(idx + 1);
                result.truncated = true;
                return;
            }
        }
    }
    result.truncated = byte_truncated;
}

/// Length of `bytes` without a UTF-8 character that was cut off at the end. Text in another
/// encoding keeps its full length unless its last bytes look like such a character.
#[must_use]
pub fn complete_utf8_len(bytes: &[u8]) -> usize {
    match std::str::from_utf8(bytes) {
        Err(e) if e.error_len().is_none() => e.valid_up_to(),
        _ => bytes.len(),
    }
}

/// Decodes raw bytes using BOM detection (`UTF-8`, `UTF-16 LE`, `UTF-16 BE`),
/// strict `UTF-8`, or single-byte Latin-1/ACP fallback, enforcing the 4000-line ceiling.
#[must_use]
pub fn decode_text_preview(bytes: &[u8], byte_truncated: bool) -> PreviewResult {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let (chunks, _) = bytes[2..].as_chunks::<2>();
        let mut units = Vec::with_capacity(chunks.len());
        for &chunk in chunks {
            units.push(u16::from_le_bytes(chunk));
        }
        let mut res = PreviewResult {
            kind: PreviewKind::Text,
            state: PreviewState::Ready,
            text: String::from_utf16_lossy(&units),
            ..Default::default()
        };
        limit_preview_lines(&mut res, byte_truncated);
        return res;
    }

    if bytes.starts_with(&[0xFE, 0xFF]) {
        let (chunks, _) = bytes[2..].as_chunks::<2>();
        let mut units = Vec::with_capacity(chunks.len());
        for &chunk in chunks {
            units.push(u16::from_be_bytes(chunk));
        }
        let mut res = PreviewResult {
            kind: PreviewKind::Text,
            state: PreviewState::Ready,
            text: String::from_utf16_lossy(&units),
            ..Default::default()
        };
        limit_preview_lines(&mut res, byte_truncated);
        return res;
    }

    let payload = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        &bytes[3..]
    } else {
        bytes
    };

    if payload.is_empty() {
        return PreviewResult {
            kind: PreviewKind::Text,
            state: PreviewState::Ready,
            truncated: byte_truncated,
            ..Default::default()
        };
    }

    let text = match std::str::from_utf8(payload) {
        Ok(s) => s.to_owned(),
        Err(_) => payload.iter().map(|&b| char::from(b)).collect(),
    };

    let mut res = PreviewResult {
        kind: PreviewKind::Text,
        state: PreviewState::Ready,
        text,
        ..Default::default()
    };
    limit_preview_lines(&mut res, byte_truncated);
    res
}

// ---------------------------------------------------------------------------
// Pure ZIP EOCD & Central Directory parser
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ZipEocd {
    pub entry_count: u16,
    pub cd_size: u32,
    pub cd_offset: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ZipCdEntry {
    pub name: String,
    pub uncompressed_size: u32,
}

fn read_u16_le(slice: &[u8], offset: usize) -> Option<u16> {
    let bytes: [u8; 2] = slice.get(offset..offset + 2)?.try_into().ok()?;
    Some(u16::from_le_bytes(bytes))
}

fn read_u32_le(slice: &[u8], offset: usize) -> Option<u32> {
    let bytes: [u8; 4] = slice.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

#[must_use]
pub fn parse_zip_eocd(tail: &[u8]) -> Option<ZipEocd> {
    if tail.len() < 22 {
        return None;
    }
    let slice = if tail.len() > K_MAX_ZIP_EOCD_TAIL_BYTES {
        &tail[tail.len() - K_MAX_ZIP_EOCD_TAIL_BYTES..]
    } else {
        tail
    };
    for i in (0..=slice.len() - 22).rev() {
        if read_u32_le(slice, i) == Some(0x0605_4B50) {
            return Some(ZipEocd {
                entry_count: read_u16_le(slice, i + 10)?,
                cd_size: read_u32_le(slice, i + 12)?,
                cd_offset: read_u32_le(slice, i + 16)?,
            });
        }
    }
    None
}

#[must_use]
pub fn parse_zip_central_directory(cd: &[u8], max_entries: usize) -> Vec<ZipCdEntry> {
    let bounded = &cd[..cd.len().min(K_MAX_ZIP_CD_BYTES)];
    let mut entries = Vec::new();
    let mut pos = 0usize;
    while pos + 46 <= bounded.len() && entries.len() < max_entries {
        if read_u32_le(bounded, pos) != Some(0x0201_4B50) {
            break;
        }
        let Some(uncompressed_size) = read_u32_le(bounded, pos + 24) else {
            break;
        };
        let Some(name_len) = read_u16_le(bounded, pos + 28).map(usize::from) else {
            break;
        };
        let Some(extra_len) = read_u16_le(bounded, pos + 30).map(usize::from) else {
            break;
        };
        let Some(comment_len) = read_u16_le(bounded, pos + 32).map(usize::from) else {
            break;
        };
        let Some(name_end) = pos.checked_add(46).and_then(|v| v.checked_add(name_len)) else {
            break;
        };
        let Some(name_bytes) = bounded.get(pos + 46..name_end) else {
            break;
        };
        let name = String::from_utf8_lossy(name_bytes).into_owned();
        entries.push(ZipCdEntry {
            name,
            uncompressed_size,
        });
        let Some(next_pos) = name_end
            .checked_add(extra_len)
            .and_then(|v| v.checked_add(comment_len))
        else {
            break;
        };
        pos = next_pos;
    }
    entries
}

#[must_use]
pub fn format_zip_archive_listing(entry_count: u16, entries: &[ZipCdEntry]) -> PreviewResult {
    let mut listing = format!(
        "ZIP Archive \u{2022} {entry_count} {}\n\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n",
        if entry_count == 1 { "entry" } else { "entries" }
    );
    for entry in entries {
        listing.push_str(&entry.name);
        if !entry.name.ends_with('/') {
            listing.push_str(&format!("   ({} B)", entry.uncompressed_size));
        }
        listing.push('\n');
    }
    PreviewResult {
        kind: PreviewKind::Text,
        state: PreviewState::Ready,
        text: listing,
        is_archive_listing: true,
        truncated: entries.len() < usize::from(entry_count),
        ..Default::default()
    }
}

/// Parses an entire in-memory ZIP buffer via EOCD + Central Directory.
#[must_use]
pub fn parse_zip_preview_from_bytes(zip_bytes: &[u8]) -> Option<PreviewResult> {
    let eocd = parse_zip_eocd(zip_bytes)?;
    let cd_start = eocd.cd_offset as usize;
    let cd_len = (eocd.cd_size as usize).min(K_MAX_ZIP_CD_BYTES);
    let cd_end = cd_start.checked_add(cd_len)?;
    let cd_slice = zip_bytes.get(cd_start..cd_end.min(zip_bytes.len()))?;
    if cd_slice.len() < 46 {
        return None;
    }
    let entries = parse_zip_central_directory(cd_slice, K_MAX_ZIP_ENTRIES_SHOWN);
    Some(format_zip_archive_listing(eocd.entry_count, &entries))
}

// ---------------------------------------------------------------------------
// EXIF orientation transform model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExifTransform {
    pub rotation_degrees: u16,
    pub flip_horizontal: bool,
    pub flip_vertical: bool,
    pub swaps_dimensions: bool,
}

#[must_use]
pub const fn exif_transform_for_orientation(orientation: u16) -> ExifTransform {
    match orientation {
        2 => ExifTransform {
            rotation_degrees: 0,
            flip_horizontal: true,
            flip_vertical: false,
            swaps_dimensions: false,
        },
        3 => ExifTransform {
            rotation_degrees: 180,
            flip_horizontal: false,
            flip_vertical: false,
            swaps_dimensions: false,
        },
        4 => ExifTransform {
            rotation_degrees: 0,
            flip_horizontal: false,
            flip_vertical: true,
            swaps_dimensions: false,
        },
        5 => ExifTransform {
            rotation_degrees: 90,
            flip_horizontal: true,
            flip_vertical: false,
            swaps_dimensions: true,
        },
        6 => ExifTransform {
            rotation_degrees: 90,
            flip_horizontal: false,
            flip_vertical: false,
            swaps_dimensions: true,
        },
        7 => ExifTransform {
            rotation_degrees: 270,
            flip_horizontal: true,
            flip_vertical: false,
            swaps_dimensions: true,
        },
        8 => ExifTransform {
            rotation_degrees: 270,
            flip_horizontal: false,
            flip_vertical: false,
            swaps_dimensions: true,
        },
        _ => ExifTransform {
            rotation_degrees: 0,
            flip_horizontal: false,
            flip_vertical: false,
            swaps_dimensions: false,
        },
    }
}

#[must_use]
pub const fn apply_exif_dimensions(width: u32, height: u32, orientation: u16) -> (u32, u32) {
    let xform = exif_transform_for_orientation(orientation);
    if xform.swaps_dimensions {
        (height, width)
    } else {
        (width, height)
    }
}

#[must_use]
pub fn scale_preview_dimensions(width: u32, height: u32, max_dimension: u32) -> (u32, u32) {
    if width <= max_dimension && height <= max_dimension {
        return (width, height);
    }
    let max_d = f64::from(max_dimension);
    let scale = (max_d / f64::from(width)).min(max_d / f64::from(height));
    let target_w = ((f64::from(width) * scale + 0.5) as u32).max(1);
    let target_h = ((f64::from(height) * scale + 0.5) as u32).max(1);
    (target_w, target_h)
}

pub fn validate_image_preview_dimensions(width: u32, height: u32) -> Result<(), PreviewState> {
    if width > K_MAX_IMAGE_SOURCE_DIM || height > K_MAX_IMAGE_SOURCE_DIM {
        return Err(PreviewState::TooLarge);
    }
    if width == 0 || height == 0 {
        return Err(PreviewState::Unsupported);
    }
    let byte_count = u64::from(width) * u64::from(height) * 4;
    if byte_count > K_MAX_IMAGE_PIXEL_BYTES {
        return Err(PreviewState::TooLarge);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_sniff_bom_and_line_truncation() {
        assert!(!sniff_text_content(&[b'a', 0, b'b']));
        assert!(sniff_text_content(b"hello\nworld\t123"));
        assert_eq!(text_preview_byte_budget(0), K_DEFAULT_TEXT_PREVIEW_BYTES);
        assert_eq!(
            text_preview_byte_budget(1024 * 1024),
            K_MAX_TEXT_PREVIEW_BYTES
        );

        // UTF-8 BOM
        let utf8 = decode_text_preview(b"\xEF\xBB\xBFhello", false);
        assert_eq!(utf8.kind, PreviewKind::Text);
        assert_eq!(utf8.state, PreviewState::Ready);
        assert_eq!(utf8.text, "hello");

        // UTF-16 LE BOM
        let mut le = vec![0xFFu8, 0xFE];
        for u in "hi".encode_utf16() {
            le.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(decode_text_preview(&le, false).text, "hi");

        // 4000-line truncation
        let many_lines = "x\n".repeat(4005);
        let trunc = decode_text_preview(many_lines.as_bytes(), false);
        assert!(trunc.truncated);
        assert_eq!(
            trunc.text.matches('\n').count(),
            K_TEXT_PREVIEW_LINE_CEILING
        );
    }

    #[test]
    fn zip_cd_parser_and_exif_transform() {
        // Minimal valid ZIP central directory + EOCD for "a.txt" (size 12)
        let mut cd = Vec::new();
        cd.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        cd.extend_from_slice(&[0u8; 20]); // offsets 4..24
        cd.extend_from_slice(&12u32.to_le_bytes()); // uncompressed size @ 24
        cd.extend_from_slice(&5u16.to_le_bytes()); // name len @ 28
        cd.extend_from_slice(&0u16.to_le_bytes()); // extra len @ 30
        cd.extend_from_slice(&0u16.to_le_bytes()); // comment len @ 32
        cd.extend_from_slice(&[0u8; 12]); // 34..46
        cd.extend_from_slice(b"a.txt");

        let mut eocd = [0u8; 22];
        eocd[0..4].copy_from_slice(&0x0605_4B50u32.to_le_bytes());
        eocd[10..12].copy_from_slice(&1u16.to_le_bytes());
        eocd[12..16].copy_from_slice(&(cd.len() as u32).to_le_bytes());
        eocd[16..20].copy_from_slice(&0u32.to_le_bytes());

        let mut zip_buf = cd;
        zip_buf.extend_from_slice(&eocd);

        let res = parse_zip_preview_from_bytes(&zip_buf).unwrap();
        assert!(res.is_archive_listing);
        assert!(res.text.contains("a.txt   (12 B)"));
        assert!(!res.truncated);

        assert_eq!(apply_exif_dimensions(4000, 3000, 6), (3000, 4000));
        assert_eq!(scale_preview_dimensions(3200, 1600, 1600), (1600, 800));
        assert_eq!(
            validate_image_preview_dimensions(20_000, 100),
            Err(PreviewState::TooLarge)
        );
    }

    #[test]
    fn only_the_start_of_a_very_long_line_is_drawn() {
        assert_eq!(drawable_line_part("short é"), "short é");
        let long = "é".repeat(1_000_000);
        let part = drawable_line_part(&long);
        assert_eq!(part.chars().count(), 4096);
        assert!(long.starts_with(part));
    }

    #[test]
    fn cloud_folders_are_told_from_links() {
        for tag in [0x9000_001A, 0x9000_101A, 0x9000_601A, 0x9000_F01A] {
            assert!(is_cloud_folder_tag(tag), "{tag:08X}");
        }
        // No tag, junction, symbolic link, WSL link.
        for tag in [0, 0xA000_0003, 0xA000_000C, 0xA000_001D] {
            assert!(!is_cloud_folder_tag(tag), "{tag:08X}");
        }
    }
}
