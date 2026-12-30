//! Shared Win32 path, formatting, and known-folder helpers for `ff_ui::shell`.

use std::time::{Duration, SystemTime};

use ff_search::needle::AsciiFoldNeedle;
use ff_search::search::{MatchTier, classify_match_view_with_needle};
use ff_ui_core::explorer_types::{ExplorerFileItem, SearchMatchTier};
use ff_ui_core::seams::display_path::strip_display_path_prefix;
use ff_ui_core::ui_theme::RectF;
use ff_ui_win32::extended_path::extended_length_path_wide;
use ff_ui_win32::util::{from_wide, to_wide, to_wide_null};
use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, GetFileAttributesW, INVALID_FILE_ATTRIBUTES,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{KF_FLAG_DONT_VERIFY, SHGetKnownFolderPath};
use windows_core::{GUID, PCWSTR};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn FileTimeToSystemTime(lpfiletime: *const FILETIME, lpsystemtime: *mut SYSTEMTIME) -> i32;
    fn SystemTimeToTzSpecificLocalTime(
        lptimezoneinformation: *const core::ffi::c_void,
        lpuniversaltime: *const SYSTEMTIME,
        lplocaltime: *mut SYSTEMTIME,
    ) -> i32;
    fn TzSpecificLocalTimeToSystemTime(
        lptimezoneinformation: *const core::ffi::c_void,
        lplocaltime: *const SYSTEMTIME,
        lpuniversaltime: *mut SYSTEMTIME,
    ) -> i32;
    fn SystemTimeToFileTime(lpsystemtime: *const SYSTEMTIME, lpfiletime: *mut FILETIME) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegGetValueW(
        hkey: isize,
        lpsubkey: *const u16,
        lpvalue: *const u16,
        dwflags: u32,
        pdwtype: *mut u32,
        pvdata: *mut core::ffi::c_void,
        pcbdata: *mut u32,
    ) -> i32;
}

#[must_use]
pub fn system_prefers_dark_mode() -> bool {
    const HKEY_CURRENT_USER: isize = -0x7FFF_FFFFi32 as isize;
    const RRF_RT_REG_DWORD: u32 = 0x0000_0010;
    let subkey = to_wide_null(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let value = to_wide_null("AppsUseLightTheme");
    let mut light: u32 = 0;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;
    // SAFETY: Stack `light` matches `size` (`u32`) for `RegGetValueW`.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            core::ptr::null_mut(),
            (&raw mut light).cast(),
            &raw mut size,
        )
    };
    if status == 0 { light == 0 } else { true }
}

#[must_use]
pub const fn offset_rect(
    rect: ff_ui_core::ui_theme::RectF,
    dx: f32,
    dy: f32,
) -> ff_ui_core::ui_theme::RectF {
    ff_ui_core::ui_theme::RectF::new(
        rect.left + dx,
        rect.top + dy,
        rect.right + dx,
        rect.bottom + dy,
    )
}

#[must_use]
pub fn resolve_effective_theme(
    base: &ff_ui_core::ui_theme::UiTheme,
) -> ff_ui_core::ui_theme::UiTheme {
    if !ff_ui_win32::ui_style::system_high_contrast() {
        return *base;
    }
    let mut hc = *base;
    let win_bg = ff_ui_win32::ui_style::from_d2d_color(ff_ui_win32::ui_style::sys_color_d2d(
        windows::Win32::Graphics::Gdi::COLOR_WINDOW,
    ));
    let btn_face = ff_ui_win32::ui_style::from_d2d_color(ff_ui_win32::ui_style::sys_color_d2d(
        windows::Win32::Graphics::Gdi::COLOR_BTNFACE,
    ));
    let win_text = ff_ui_win32::ui_style::from_d2d_color(ff_ui_win32::ui_style::sys_color_d2d(
        windows::Win32::Graphics::Gdi::COLOR_WINDOWTEXT,
    ));
    let hi_bg = ff_ui_win32::ui_style::from_d2d_color(ff_ui_win32::ui_style::sys_color_d2d(
        windows::Win32::Graphics::Gdi::COLOR_HIGHLIGHT,
    ));
    let hi_text = ff_ui_win32::ui_style::from_d2d_color(ff_ui_win32::ui_style::sys_color_d2d(
        windows::Win32::Graphics::Gdi::COLOR_HIGHLIGHTTEXT,
    ));
    let gray_text = ff_ui_win32::ui_style::from_d2d_color(ff_ui_win32::ui_style::sys_color_d2d(
        windows::Win32::Graphics::Gdi::COLOR_GRAYTEXT,
    ));
    // Views draw the normal text color on hovered, pressed and selected items.
    let item_fill = ff_ui_core::ui_theme::high_contrast_item_fill(hi_bg, win_bg, win_text);
    hc.background = win_bg;
    hc.surface = win_bg;
    hc.surface_elevated = btn_face;
    hc.surface_subtle = btn_face;
    hc.mica_fallback = win_bg;
    hc.mica_plate = btn_face;
    hc.mica_plate_opaque = btn_face;
    hc.content_layer = win_bg;
    hc.content_layer_opaque = win_bg;
    hc.card_fill = btn_face;
    hc.card_stroke = win_text;
    hc.control_fill = btn_face;
    hc.control_hover = item_fill;
    hc.control_press = item_fill;
    hc.control_stroke = win_text;
    hc.input_active_bg = win_bg;
    hc.tab_active_fill = win_bg;
    hc.tab_inactive_hover = item_fill;
    hc.border = win_text;
    hc.divider_subtle = win_text;
    hc.search_border = win_text;
    hc.search_text = win_text;
    hc.search_placeholder = gray_text;
    hc.text = win_text;
    hc.text_secondary = win_text;
    hc.text_tertiary = gray_text;
    hc.text_disabled = gray_text;
    hc.text_on_accent = hi_text;
    hc.accent = hi_bg;
    hc.accent_hover = hi_bg;
    hc.selection_soft = item_fill;
    hc.selection_fill = item_fill;
    hc.selection_stroke = win_text;
    hc.focus_stroke = win_text;
    hc.hover_overlay = item_fill;
    hc.press_overlay = item_fill;
    hc.drop_target_stroke = hi_bg;
    hc.info = hi_bg;
    hc.success = hi_bg;
    hc.warning = win_text;
    hc.error = win_text;
    hc.badge_active_bg = btn_face;
    hc.badge_active_text = win_text;
    hc.badge_degraded_bg = btn_face;
    hc.badge_degraded_text = win_text;
    hc.folder_glyph = hi_bg;
    hc.file_glyph = win_text;
    hc.drive_bar_normal = hi_bg;
    hc.drive_bar_caution = hi_bg;
    hc.drive_bar_critical = hi_bg;
    hc
}

pub const UIA_CONTROL_BUTTON: i32 = 50000;
pub const UIA_CONTROL_EDIT: i32 = 50004;
pub const UIA_CONTROL_LIST: i32 = 50008;
pub const UIA_CONTROL_LIST_ITEM: i32 = 50007;
pub const UIA_CONTROL_PANE: i32 = 50033;
pub const UIA_CONTROL_TAB_ITEM: i32 = 50019;
pub const UIA_CONTROL_TEXT: i32 = 50020;
pub const UIA_CONTROL_TOOLBAR: i32 = 50021;
pub const UIA_CONTROL_TREE: i32 = 50023;
pub const UIA_CONTROL_TREE_ITEM: i32 = 50024;
pub const UIA_CONTROL_GROUP: i32 = 50026;

#[derive(Debug, Clone, Default)]
pub struct UiaSurfaceNodeDesc {
    pub key: String,
    pub parent_key: String,
    pub name: String,
    pub automation_id: String,
    pub value: String,
    pub control_type: i32,
    pub bounds_dip: ff_ui_core::ui_theme::RectF,
    pub selected: bool,
    pub expanded: bool,
    pub has_expand_collapse: bool,
}

impl UiaSurfaceNodeDesc {
    #[must_use]
    pub fn new(
        key: impl Into<String>,
        name: impl Into<String>,
        control_type: i32,
        bounds_dip: ff_ui_core::ui_theme::RectF,
    ) -> Self {
        Self {
            key: key.into(),
            parent_key: String::new(),
            name: name.into(),
            automation_id: String::new(),
            value: String::new(),
            control_type,
            bounds_dip,
            selected: false,
            expanded: false,
            has_expand_collapse: false,
        }
    }
}

pub const K_GLYPH_HOME: &str = "\u{E80F}";
pub const K_GLYPH_GALLERY: &str = "\u{EB9F}";
pub const K_GLYPH_THIS_PC: &str = "\u{E7F4}";
pub const K_GLYPH_FOLDER: &str = "\u{E8B7}";
pub const K_GLYPH_FILE: &str = "\u{E8A5}";
pub const K_GLYPH_STORAGE: &str = "\u{E9D9}";

#[must_use]
pub fn join_path(folder: &str, name: &str) -> String {
    if folder.is_empty() {
        return name.to_owned();
    }
    if name.is_empty() {
        return folder.to_owned();
    }
    if folder.ends_with('\\') || folder.ends_with('/') {
        format!("{folder}{name}")
    } else {
        format!("{folder}\\{name}")
    }
}

#[must_use]
pub fn normalize_folder_path(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let replaced = raw.replace('/', "\\");
    let mut path = strip_display_path_prefix(&replaced);
    let b = path.as_bytes();
    if b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        path.push('\\');
        return path;
    }
    while path.len() > 3 && path.ends_with('\\') {
        path.pop();
    }
    path
}

#[must_use]
pub fn parent_directory_of(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let norm = normalize_folder_path(path);
    let b = norm.as_bytes();
    if norm.len() <= 3 && b.len() >= 2 && b[1] == b':' {
        return String::new();
    }
    let Some(sep) = norm.rfind('\\') else {
        return String::new();
    };
    if sep == 2 && b.get(1) == Some(&b':') {
        return norm[..3].to_owned();
    }
    if sep == 0 {
        return String::new();
    }
    norm[..sep].to_owned()
}

#[must_use]
pub fn file_name_of(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let norm = normalize_folder_path(path);
    let b = norm.as_bytes();
    if norm.len() <= 3 && b.len() >= 2 && b[1] == b':' {
        return norm;
    }
    match norm.rfind('\\') {
        Some(sep) if sep + 1 < norm.len() => norm[sep + 1..].to_owned(),
        _ => norm,
    }
}

#[must_use]
pub fn extract_extension_lower(name: &str) -> String {
    let Some(dot) = name.rfind('.') else {
        return String::new();
    };
    if dot == 0 || dot + 1 >= name.len() {
        return String::new();
    }
    name[dot..].to_lowercase()
}

#[must_use]
pub fn format_display_name(
    raw_name: &str,
    is_directory: bool,
    ext_lower: &str,
    show_extensions: bool,
) -> String {
    if show_extensions || is_directory || ext_lower.is_empty() {
        return raw_name.to_owned();
    }
    if raw_name.len() > ext_lower.len() {
        raw_name[..raw_name.len() - ext_lower.len()].to_owned()
    } else {
        raw_name.to_owned()
    }
}

#[must_use]
pub fn describe_type_label(is_directory: bool, ext_lower: &str) -> String {
    if is_directory {
        return "File folder".to_owned();
    }
    if ext_lower.is_empty() {
        return "File".to_owned();
    }
    match ext_lower {
        ".txt" => "Text Document".to_owned(),
        ".md" => "Markdown Document".to_owned(),
        ".pdf" => "PDF Document".to_owned(),
        ".doc" | ".docx" => "Word Document".to_owned(),
        ".xls" | ".xlsx" => "Excel Worksheet".to_owned(),
        ".ppt" | ".pptx" => "PowerPoint Presentation".to_owned(),
        ".png" => "PNG Image".to_owned(),
        ".jpg" | ".jpeg" => "JPEG Image".to_owned(),
        ".webp" => "WebP Image".to_owned(),
        ".gif" => "GIF Image".to_owned(),
        ".svg" => "SVG Image".to_owned(),
        ".mp4" | ".mkv" | ".mov" | ".avi" => "Video File".to_owned(),
        ".mp3" | ".wav" | ".flac" | ".ogg" => "Audio File".to_owned(),
        ".zip" => "Compressed (zipped) Folder".to_owned(),
        ".7z" | ".rar" | ".tar" | ".gz" => "Archive File".to_owned(),
        ".exe" => "Application".to_owned(),
        ".dll" => "Application extension".to_owned(),
        ".lnk" => "Shortcut".to_owned(),
        ".json" => "JSON File".to_owned(),
        ".xml" => "XML File".to_owned(),
        ".html" | ".htm" => "HTML Document".to_owned(),
        ".rs" => "Rust Source".to_owned(),
        ".toml" => "TOML Document".to_owned(),
        ".cpp" | ".cc" | ".cxx" => "C++ Source".to_owned(),
        ".h" | ".hpp" => "C/C++ Header".to_owned(),
        ".py" => "Python Source".to_owned(),
        ".js" | ".ts" => "Script File".to_owned(),
        ".ps1" => "Windows PowerShell Script".to_owned(),
        ".bat" | ".cmd" => "Windows Batch File".to_owned(),
        other => format!(
            "{} File",
            other.trim_start_matches('.').to_ascii_uppercase()
        ),
    }
}

#[must_use]
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut val = bytes as f64;
    let mut unit = 0usize;
    while val >= 1024.0 && unit + 1 < UNITS.len() {
        val /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else if val >= 100.0 {
        format!("{val:.0} {}", UNITS[unit])
    } else if val >= 10.0 {
        format!("{val:.1} {}", UNITS[unit])
    } else {
        format!("{val:.2} {}", UNITS[unit])
    }
}

#[must_use]
pub fn format_with_commas(value: u64) -> String {
    let digits = value.to_string();
    if digits.len() <= 3 {
        return digits;
    }
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    let first = digits.len() % 3;
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && i >= first && (i - first).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// The local time of a `FILETIME`; `None` when it cannot be expressed.
#[must_use]
pub fn local_time_of_filetime(ft64: u64) -> Option<SYSTEMTIME> {
    let ft = FILETIME {
        dwLowDateTime: (ft64 & 0xFFFF_FFFF) as u32,
        dwHighDateTime: ((ft64 >> 32) & 0xFFFF_FFFF) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    // SAFETY: `ft` and `utc` are valid stack structs.
    if unsafe { FileTimeToSystemTime(&ft, &mut utc) } == 0 {
        return None;
    }
    let mut local = SYSTEMTIME::default();
    // SAFETY: Converts UTC `SYSTEMTIME` to local timezone.
    if unsafe { SystemTimeToTzSpecificLocalTime(core::ptr::null(), &utc, &mut local) } == 0 {
        local = utc;
    }
    Some(local)
}

#[must_use]
pub fn system_time_of_local_time(local: SYSTEMTIME) -> Option<SystemTime> {
    // Between 1601-01-01, where `FILETIME` starts, and 1970-01-01.
    const UNIX_EPOCH_SECONDS: u64 = 11_644_473_600;
    let mut utc = SYSTEMTIME::default();
    let mut ft = FILETIME::default();
    // SAFETY: Both calls read and write valid stack structs.
    let converted = unsafe {
        TzSpecificLocalTimeToSystemTime(core::ptr::null(), &local, &mut utc) != 0
            && SystemTimeToFileTime(&utc, &mut ft) != 0
    };
    let ticks = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
    let since_1601 =
        Duration::from_secs(ticks / 10_000_000) + Duration::from_nanos(ticks % 10_000_000 * 100);
    let since_1970 = since_1601.checked_sub(Duration::from_secs(UNIX_EPOCH_SECONDS))?;
    converted.then(|| SystemTime::UNIX_EPOCH + since_1970)
}

#[must_use]
pub fn format_filetime(ft64: u64) -> String {
    if ft64 == 0 {
        return String::new();
    }
    let Some(local) = local_time_of_filetime(ft64) else {
        return String::new();
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute
    )
}

#[must_use]
pub fn path_exists_on_disk(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let wide = extended_length_path_wide(path);
    // SAFETY: `wide` is NUL-terminated UTF-16.
    unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) != INVALID_FILE_ATTRIBUTES }
}

/// Expands `%NAME%` environment variables, leaving unknown names as typed.
#[must_use]
pub fn expand_environment_variables(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let expanded = after.find('%').and_then(|end| {
            let name = &after[..end];
            if name.is_empty() || name.contains(['=', '\\', '/']) {
                return None;
            }
            Some((std::env::var(name).ok()?, end))
        });
        if let Some((value, end)) = expanded {
            out.push_str(&value);
            rest = &after[end + 1..];
        } else {
            out.push('%');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Largest rectangle with the proportions of `width` x `height` centred in `bounds`.
#[must_use]
pub fn fit_rect(bounds: RectF, width: f32, height: f32) -> RectF {
    if width <= 0.0 || height <= 0.0 {
        return bounds;
    }
    let scale = (bounds.width() / width).min(bounds.height() / height);
    let (w, h) = (width * scale, height * scale);
    let left = bounds.left + (bounds.width() - w) * 0.5;
    let top = bounds.top + (bounds.height() - h) * 0.5;
    RectF::new(left, top, left + w, top + h)
}

#[must_use]
pub fn is_directory_on_disk(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let wide = extended_length_path_wide(path);
    // SAFETY: `wide` is NUL-terminated UTF-16.
    let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0
}

/// Resolves a Windows known folder using `KF_FLAG_DONT_VERIFY` so redirected cloud
/// folders never trigger hydration.
#[must_use]
pub fn get_known_folder_path_safe(folder_id: &GUID) -> String {
    // SAFETY: `SHGetKnownFolderPath` allocates a `PWSTR` freed via `CoTaskMemFree`.
    let Ok(raw) = (unsafe { SHGetKnownFolderPath(folder_id, KF_FLAG_DONT_VERIFY, None) }) else {
        return String::new();
    };
    if raw.0.is_null() {
        return String::new();
    }
    // SAFETY: `raw` is a NUL-terminated string allocated by `SHGetKnownFolderPath`.
    let slice = unsafe { raw.as_wide() };
    let path = normalize_folder_path(&from_wide(slice));
    // SAFETY: `raw.0` was allocated by `SHGetKnownFolderPath`.
    unsafe {
        CoTaskMemFree(Some(raw.0.cast()));
    }
    path
}

#[must_use]
pub fn default_system_drive_root() -> String {
    if let Ok(sys_drive) = std::env::var("SystemDrive")
        && sys_drive.len() >= 2
        && sys_drive.as_bytes()[1] == b':'
    {
        return format!(
            "{}:\\",
            (sys_drive.as_bytes()[0] as char).to_ascii_uppercase()
        );
    }
    r"C:\".to_owned()
}

/// How well `name` matches `primary`, the main term of the query, by the engine's rules.
#[must_use]
pub fn search_match_tier(name: &[u16], primary: &AsciiFoldNeedle) -> SearchMatchTier {
    match classify_match_view_with_needle(name, primary) {
        MatchTier::Exact => SearchMatchTier::Exact,
        MatchTier::Prefix => SearchMatchTier::Prefix,
        MatchTier::WordBoundary => SearchMatchTier::WordPrefix,
        MatchTier::Substring => SearchMatchTier::Substring,
        MatchTier::PathOnly => SearchMatchTier::Subsequence,
    }
}

#[must_use]
pub fn snapshot_entry_to_explorer_item(
    folder_path: &str,
    entry: &ff_protocol::snapshot_format::SnapshotDirectoryEntry,
    show_extensions: bool,
) -> ExplorerFileItem {
    let raw_name = from_wide(&entry.name);
    let ext_lower = if entry.is_directory {
        String::new()
    } else {
        extract_extension_lower(&raw_name)
    };
    ExplorerFileItem {
        name: format_display_name(&raw_name, entry.is_directory, &ext_lower, show_extensions),
        full_path: join_path(folder_path, &raw_name),
        parent_path: folder_path.to_owned(),
        extension: ext_lower.clone(),
        type_label: describe_type_label(entry.is_directory, &ext_lower),
        size_bytes: entry.size_bytes,
        allocated_size_bytes: entry.allocated_size_bytes,
        allocated_size_known: entry.allocated_size_known,
        modified_time: entry.last_modified_time,
        created_time: entry.creation_time,
        attributes: entry.attributes,
        is_directory: entry.is_directory,
        is_cloud_placeholder: ff_ui_core::preview_model::is_cloud_placeholder_attributes(
            entry.attributes,
        ),
        is_hidden: (entry.attributes & FILE_ATTRIBUTE_HIDDEN.0) != 0,
        persistent_indexed: entry.volume_row_id != 0,
        volume_row_id: entry.volume_row_id,
        frn: entry.file_id_low,
        frn_high: entry.file_id_high,
        parent_frn: entry.parent_id_low,
        folder_size_known: false,
        folder_size_bytes: 0,
        folder_item_count: 0,
        match_tier: SearchMatchTier::Substring,
    }
}

#[inline]
fn compare_natural_win32(left: &str, right: &str) -> std::cmp::Ordering {
    #[link(name = "shlwapi")]
    unsafe extern "system" {
        fn StrCmpLogicalW(psz1: *const u16, psz2: *const u16) -> i32;
    }
    if left.len() < 256 && right.len() < 256 {
        let mut buf1 = [0u16; 260];
        let mut buf2 = [0u16; 260];
        let mut len1 = 0usize;
        for u in left.encode_utf16() {
            if len1 + 1 >= buf1.len() {
                len1 = usize::MAX;
                break;
            }
            buf1[len1] = u;
            len1 += 1;
        }
        let mut len2 = 0usize;
        for u in right.encode_utf16() {
            if len2 + 1 >= buf2.len() {
                len2 = usize::MAX;
                break;
            }
            buf2[len2] = u;
            len2 += 1;
        }
        if len1 != usize::MAX && len2 != usize::MAX {
            buf1[len1] = 0;
            buf2[len2] = 0;
            // SAFETY: `buf1` and `buf2` are NUL-terminated UTF-16 stack buffers.
            let cmp = unsafe { StrCmpLogicalW(buf1.as_ptr(), buf2.as_ptr()) };
            return cmp.cmp(&0);
        }
    }
    let w1 = to_wide_null(left);
    let w2 = to_wide_null(right);
    // SAFETY: `w1` and `w2` are NUL-terminated UTF-16 buffers.
    let cmp = unsafe { StrCmpLogicalW(w1.as_ptr(), w2.as_ptr()) };
    cmp.cmp(&0)
}

#[inline]
const fn is_safe_natural_punct(b: u8) -> bool {
    matches!(b, b'.' | b'_' | b'\\' | b':' | b' ')
}

/// Fast zero-allocation natural comparator with exact `StrCmpLogicalW` parity.
/// Resolves common ASCII filename comparisons in pure Rust and falls back to
/// `StrCmpLogicalW` on non-ASCII, special word-sort punctuation (`-`, `'`),
/// differing punctuation pairs, or numerically equal leading-zero runs.
#[must_use]
pub fn compare_natural_wide(left: &str, right: &str) -> std::cmp::Ordering {
    let lb = left.as_bytes();
    let rb = right.as_bytes();
    let mut i = 0usize;
    let mut j = 0usize;

    while i < lb.len() && j < rb.len() {
        let a = lb[i];
        let b = rb[j];
        if a >= 0x80 || b >= 0x80 {
            return compare_natural_win32(left, right);
        }

        let a_dig = a.is_ascii_digit();
        let b_dig = b.is_ascii_digit();

        if a_dig && b_dig {
            let a_start = i;
            while i < lb.len() && lb[i].is_ascii_digit() {
                i += 1;
            }
            let b_start = j;
            while j < rb.len() && rb[j].is_ascii_digit() {
                j += 1;
            }
            let mut a_sig = a_start;
            while a_sig < i && lb[a_sig] == b'0' {
                a_sig += 1;
            }
            let mut b_sig = b_start;
            while b_sig < j && rb[b_sig] == b'0' {
                b_sig += 1;
            }
            let a_sig_len = i - a_sig;
            let b_sig_len = j - b_sig;
            // Windows `StrCmpLogicalW` parses numbers into a 32-bit int; defer runs >= 9 digits
            // to `StrCmpLogicalW` for exact overflow/truncation parity.
            if a_sig_len >= 9 || b_sig_len >= 9 {
                return compare_natural_win32(left, right);
            }
            if a_sig_len != b_sig_len {
                return a_sig_len.cmp(&b_sig_len);
            }
            let ord = lb[a_sig..i].cmp(&rb[b_sig..j]);
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
            // Numerically equal digit runs with differing leading-zero counts: defer to Win32 tie-break.
            if (i - a_start) != (j - b_start) {
                return compare_natural_win32(left, right);
            }
            continue;
        }

        let a_alpha = a.is_ascii_alphabetic();
        let b_alpha = b.is_ascii_alphabetic();

        if a_alpha && b_alpha {
            let ca = a.to_ascii_lowercase();
            let cb = b.to_ascii_lowercase();
            if ca != cb {
                return ca.cmp(&cb);
            }
            i += 1;
            j += 1;
            continue;
        }

        if a_dig && b_alpha {
            return std::cmp::Ordering::Less;
        }
        if a_alpha && b_dig {
            return std::cmp::Ordering::Greater;
        }

        if a == b && is_safe_natural_punct(a) {
            i += 1;
            j += 1;
            continue;
        }

        if is_safe_natural_punct(a) && (b_dig || b_alpha) {
            return std::cmp::Ordering::Less;
        }
        if (a_dig || a_alpha) && is_safe_natural_punct(b) {
            return std::cmp::Ordering::Greater;
        }

        return compare_natural_win32(left, right);
    }

    // Prefix end: verify no remaining hyphen/apostrophe/non-ASCII could affect collation.
    if i == lb.len() && j == rb.len() {
        return std::cmp::Ordering::Equal;
    }
    lb.len().cmp(&rb.len())
}

/// The start of a string in a form that orders like [`compare_natural_wide`], so that sorting a
/// long list rarely has to look at the strings again.
///
/// [`Self::compare`] gives an answer only where that function would give the same one without
/// asking `StrCmpLogicalW`. Everything else is left to it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct NaturalSortKey {
    /// One byte per letter or separator. A number is its digit count, its digits and its count
    /// of leading zeros.
    bytes: u128,
    /// How many of the 16 bytes were filled in.
    len: u8,
}

/// Most digits after leading zeros that [`compare_natural_wide`] compares itself.
const K_MAX_NATURAL_DIGITS: usize = 8;

impl NaturalSortKey {
    const END: u8 = 0x01;
    const LEADING_ZEROS: u8 = 0x10;

    pub(crate) fn new(text: &str) -> Self {
        let text = text.as_bytes();
        let mut key = [0u8; 16];
        let mut len = 0usize;
        let mut i = 0usize;
        while len < key.len() {
            let Some(&b) = text.get(i) else {
                key[len] = Self::END;
                len += 1;
                break;
            };
            if b.is_ascii_digit() {
                let digits = count_while(&text[i..], |d| d.is_ascii_digit());
                let zeros = count_while(&text[i..i + digits], |d| d == b'0');
                let significant = &text[i + zeros..i + digits];
                if significant.len() > K_MAX_NATURAL_DIGITS || zeros > 0x0f {
                    break;
                }
                let token = std::iter::once(b'0' + significant.len() as u8)
                    .chain(significant.iter().copied())
                    .chain(std::iter::once(Self::LEADING_ZEROS + zeros as u8));
                for (slot, byte) in key[len..].iter_mut().zip(token) {
                    *slot = byte;
                    len += 1;
                }
                i += digits;
                continue;
            }
            key[len] = match b {
                b'.' => 0x02,
                b'_' => 0x03,
                b'\\' => 0x04,
                b':' => 0x05,
                b' ' => 0x06,
                _ if b.is_ascii_alphabetic() => b.to_ascii_lowercase(),
                _ => break,
            };
            len += 1;
            i += 1;
        }
        Self {
            bytes: u128::from_be_bytes(key),
            len: len as u8,
        }
    }

    #[inline]
    pub(crate) fn compare(&self, other: &Self) -> Option<std::cmp::Ordering> {
        let at = (self.bytes ^ other.bytes).leading_zeros() / 8;
        if at >= u32::from(self.len.min(other.len)) {
            return None;
        }
        let shift = 120 - at * 8;
        let (a, b) = ((self.bytes >> shift) as u8, (other.bytes >> shift) as u8);
        // Two separators, or two spellings of the same number, are up to `StrCmpLogicalW`.
        let undecided = |byte: u8| byte > Self::END && byte < b'0';
        if undecided(a) && undecided(b) {
            return None;
        }
        Some(a.cmp(&b))
    }
}

fn count_while(bytes: &[u8], keep: impl Fn(u8) -> bool) -> usize {
    bytes.iter().take_while(|b| keep(**b)).count()
}

/// Length of the start that all `texts` share and that [`compare_natural_wide`] steps over, so
/// that comparing the rest of two texts decides the same way as comparing all of them.
pub(crate) fn shared_natural_prefix<'a>(mut texts: impl Iterator<Item = &'a str>) -> usize {
    let Some(first) = texts.next() else {
        return 0;
    };
    let first = first.as_bytes();
    let mut len = first.len();
    for text in texts {
        let same = first[..len].iter().zip(text.as_bytes());
        len = same.take_while(|(a, b)| a == b).count();
    }
    let mut end = 0usize;
    while end < len {
        let digits = count_while(&first[end..len], |b| b.is_ascii_digit());
        if digits > 0 {
            // A number may go on in some of the texts, or be too long to compare here.
            if end + digits == len || digits > K_MAX_NATURAL_DIGITS {
                break;
            }
            end += digits;
        } else if first[end].is_ascii_alphabetic() || is_safe_natural_punct(first[end]) {
            end += 1;
        } else {
            break;
        }
    }
    end
}

#[must_use]
pub fn compare_ordinal_ignore_case(left: &str, right: &str) -> std::cmp::Ordering {
    let w1 = to_wide(left);
    let w2 = to_wide(right);
    ff_search::needle::compare_ordinal_u16(&w1, &w2)
}

#[must_use]
pub fn is_thumbnail_eligible_extension(ext_lower: &str) -> bool {
    matches!(
        ext_lower.to_ascii_lowercase().as_str(),
        ".png"
            | ".jpg"
            | ".jpeg"
            | ".gif"
            | ".bmp"
            | ".webp"
            | ".ico"
            | ".tif"
            | ".tiff"
            | ".heic"
            | ".avif"
            | ".svg"
            | ".jfif"
            | ".mp4"
            | ".mkv"
            | ".mov"
            | ".avi"
            | ".wmv"
            | ".webm"
            | ".m4v"
            | ".pdf"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering;

    #[test]
    fn environment_variables_expand_and_unknown_names_stay() {
        let root = std::env::var("SystemRoot").expect("SystemRoot");
        assert_eq!(
            expand_environment_variables(r"%SystemRoot%\Fonts"),
            format!(r"{root}\Fonts")
        );
        for kept in [r"C:\100%", r"C:\50% off 20%", "%FF_NO_SUCH_VARIABLE%", "%%"] {
            assert_eq!(expand_environment_variables(kept), kept);
        }
    }

    fn names_with_every_natural_sort_rule() -> Vec<String> {
        let mut names: Vec<String> = [
            "",
            "a",
            "A",
            "a.txt",
            "a txt",
            "a_txt",
            "a-txt",
            "a'b",
            "ab",
            "a1",
            "a01",
            "a001",
            "a1b",
            "a01b",
            "a10",
            "a2",
            "a 2",
            "0",
            "00",
            "000",
            "1",
            "9",
            "10",
            "123456789",
            "0123456789",
            "12345678",
            "00000000000000001",
            "0000000000000000000000001",
            "é",
            "aé",
            "a1é",
            "日本",
            "file (1).txt",
            "file (2).txt",
            "file 2.txt",
            "file10.txt",
            "file2.txt",
            r"C:\",
            r"C:\a",
            r"c:\A",
            r"C:\a\b",
            r"C:\a b",
            "abcdefghijklmnop",
            "abcdefghijklmno",
            "abcdefghijklmnopq",
            "abcdefghijklmno1",
            "abcdefghijklmno12",
            "abcdefghijklmn123",
            "ABCDEFGHIJKLMNOPQ",
            "[a]",
            "~a",
            "#1",
            "a\tb",
        ]
        .map(str::to_owned)
        .into();
        // Short strings over the characters with special rules, and longer ones that run past
        // the end of a key.
        let alphabet = ['a', 'B', '0', '1', '9', '.', '_', '-', ' ', '\\', 'é'];
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        for i in 0..400 {
            let long = i % 3 == 0;
            let len = if long { 14 + i % 7 } else { 1 + i % 6 };
            let mut name = String::new();
            for _ in 0..len {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                name.push(alphabet[(state % if long { 5 } else { 11 }) as usize]);
            }
            names.push(name);
        }
        names
    }

    /// A key may leave a pair undecided, but must never contradict the comparator.
    #[test]
    fn natural_sort_keys_agree_with_the_comparator() {
        let names = names_with_every_natural_sort_rule();
        let keys: Vec<_> = names.iter().map(|n| NaturalSortKey::new(n)).collect();
        let mut decided = 0usize;
        for (a, ka) in names.iter().zip(&keys) {
            for (b, kb) in names.iter().zip(&keys) {
                if let Some(ordering) = ka.compare(kb) {
                    assert_eq!(ordering, compare_natural_wide(a, b), "{a:?} vs {b:?}");
                    decided += 1;
                }
            }
        }
        assert!(decided > names.len() * names.len() / 2, "only {decided}");
        let decides = |a: &str, b: &str| NaturalSortKey::new(a).compare(&NaturalSortKey::new(b));
        assert_eq!(decides("file2.txt", "File10.txt"), Some(Ordering::Less));
        assert_eq!(decides("same", "SAME"), None);
        assert_eq!(decides("a.b", "a_b"), None);
        assert_eq!(decides("a1", "a01"), None);
        assert_eq!(decides("a-1", "a-2"), None);
    }

    #[test]
    fn a_shared_prefix_never_changes_the_order() {
        let prefix = |texts: &[&str]| shared_natural_prefix(texts.iter().copied());
        assert_eq!(prefix(&[]), 0);
        assert_eq!(prefix(&["same", "same"]), 4);
        assert_eq!(prefix(&[r"C:\Data 7\a", r"C:\Data 7\b"]), 10);
        assert_eq!(prefix(&["IMG_10.jpg", "IMG_12.jpg"]), 4, "inside a number");
        assert_eq!(prefix(&["IMG_1", "IMG_12"]), 4, "a number that goes on");
        assert_eq!(prefix(&["a-b1", "a-b2"]), 1, "StrCmpLogicalW decides");
        assert_eq!(prefix(&["a123456789b", "a123456789c"]), 1);
        assert_eq!(prefix(&["aé1", "aé2"]), 1);

        let names = names_with_every_natural_sort_rule();
        for start in [
            r"C:\Users\",
            "IMG_",
            "report 07 ",
            "x-",
            "é",
            "12",
            "0000000001_",
        ] {
            for pair in names.windows(2) {
                let (a, b) = (format!("{start}{}", pair[0]), format!("{start}{}", pair[1]));
                let skipped = prefix(&[&a, &b]);
                let (ka, kb) = (
                    NaturalSortKey::new(&a[skipped..]),
                    NaturalSortKey::new(&b[skipped..]),
                );
                if let Some(ordering) = ka.compare(&kb) {
                    assert_eq!(ordering, compare_natural_wide(&a, &b), "{a:?} vs {b:?}");
                }
            }
        }
    }

    #[test]
    fn fitted_pictures_keep_their_proportions() {
        let square = RectF::new(10.0, 20.0, 110.0, 120.0);
        assert_eq!(
            fit_rect(square, 1600.0, 800.0),
            RectF::new(10.0, 45.0, 110.0, 95.0)
        );
        assert_eq!(
            fit_rect(square, 50.0, 100.0),
            RectF::new(35.0, 20.0, 85.0, 120.0)
        );
        assert_eq!(fit_rect(square, 0.0, 5.0), square);
    }

    #[test]
    fn compare_natural_wide_matches_win32_str_cmp_logical_w_exhaustively() {
        let samples = [
            "",
            "a",
            "A",
            "b",
            "0",
            "00",
            "01",
            "1",
            "2",
            "10",
            "010",
            "100",
            "999999999999999999999999999999",
            "999999999999999999999999999998",
            "1000000000000000000000000000000",
            "Document_0_v0.rs",
            "Document_1_v0.rs",
            "Document_2_v1.rs",
            "Document_10_v10.rs",
            "Document_10_v2.rs",
            "document_10_v2.RS",
            "Document_010_v2.rs",
            "file.txt",
            "file_1.txt",
            "file.1.txt",
            "file-1.txt",
            "file 1.txt",
            "file'1.txt",
            "file1.txt",
            "file01.txt",
            "file01a.txt",
            "file1b.txt",
            "file01b.txt",
            "file1a.txt",
            "file_a",
            "file.a",
            "file-a",
            "file a",
            "fileA",
            "filea",
            "a-b",
            "aa",
            "ab",
            "a'b",
            r"C:\Alpha\file_2.rs",
            r"C:\alpha\file_10.rs",
            r"C:\Alpha_2\file.rs",
            "café_2.txt",
            "café_10.txt",
            "cafe_2.txt",
            "日本語2.txt",
            "日本語10.txt",
        ];

        for &a in &samples {
            for &b in &samples {
                let expected = compare_natural_win32(a, b);
                let actual = compare_natural_wide(a, b);
                assert_eq!(
                    actual, expected,
                    "natural compare mismatch for ({a:?}, {b:?}): actual={actual:?} expected={expected:?}"
                );
            }
        }
    }
}
