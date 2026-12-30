//! Core Explorer shell types, layout calculation, extended-length path helpers,
//! and engine status presentation (`ExplorerTypes.h`, `ExtendedPath.h`, `EngineStatusPolicy.h`).

use crate::ui_theme::RectF;
use ff_protocol::windows_path::strip_windows_path_prefix;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExplorerViewKind {
    #[default]
    Home,
    Gallery,
    ThisPc,
    Folder,
    Search,
    DiskMap,
    StorageAnalysis,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FileDisplayMode {
    #[default]
    Details,
    ExtraLargeIcons,
    LargeIcons,
    MediumIcons,
    SmallIcons,
    List,
    Tiles,
}

/// Alias matching `SPEC.md` wording.
pub type DisplayMode = FileDisplayMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExplorerSortField {
    #[default]
    Name,
    DateModified,
    Type,
    Size,
    Path,
    Relevance,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InspectorPaneMode {
    #[default]
    None,
    Details,
    Preview,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum SearchMatchTier {
    Exact,
    Prefix,
    WordPrefix,
    #[default]
    Substring,
    Subsequence,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExplorerFileItem {
    pub name: String,
    pub full_path: String,
    pub parent_path: String,
    pub extension: String,
    pub type_label: String,
    pub size_bytes: u64,
    pub allocated_size_bytes: u64,
    pub allocated_size_known: bool,
    pub modified_time: u64,
    pub created_time: u64,
    pub attributes: u32,
    pub is_directory: bool,
    pub is_cloud_placeholder: bool,
    pub is_hidden: bool,
    pub persistent_indexed: bool,
    pub volume_row_id: i64,
    pub frn: u64,
    pub frn_high: u64,
    pub parent_frn: u64,
    pub folder_size_known: bool,
    pub folder_size_bytes: u64,
    pub folder_item_count: u64,
    pub match_tier: SearchMatchTier,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExplorerTabInfo {
    pub id: u64,
    pub view_kind: ExplorerViewKind,
    pub title: String,
    pub path: String,
    pub active: bool,
    pub loading: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ExplorerSearchState {
    pub active: bool,
    pub query: String,
    pub scope_everywhere: bool,
    pub type_chip: String,
    pub size_chip: String,
    pub date_chip: String,
    pub result_count: usize,
    pub truncated: bool,
    pub searching: bool,
    pub elapsed_ms: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExplorerStatusInfo {
    /// `None` for views that do not list items.
    pub item_count: Option<usize>,
    pub selected_count: usize,
    pub selected_bytes: u64,
    pub selected_bytes_known: bool,
    pub engine_connected: bool,
    pub privileged_live_index: bool,
    pub background_index_ready: bool,
    pub index_badge_text: String,
    pub transient_notice: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ExplorerShellRects {
    pub window: RectF,
    pub tab_bar: RectF,
    pub nav_bar: RectF,
    pub command_bar: RectF,
    pub sidebar: RectF,
    pub sidebar_splitter: RectF,
    pub search_strip: RectF,
    pub content: RectF,
    pub inspector_splitter: RectF,
    pub inspector: RectF,
    pub status_bar: RectF,
}

#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn compute_explorer_shell_rects(
    width_dip: f32,
    height_dip: f32,
    maximized: bool,
    sidebar_visible: bool,
    sidebar_width_dip: f32,
    search_strip_visible: bool,
    inspector_visible: bool,
    inspector_width_dip: f32,
) -> ExplorerShellRects {
    let mut r = ExplorerShellRects::default();
    let w = if width_dip > 0.0 { width_dip } else { 0.0 };
    let h = if height_dip > 0.0 { height_dip } else { 0.0 };
    r.window = RectF::new(0.0, 0.0, w, h);

    let tab_h = if maximized { 32.0 } else { 40.0 };
    let nav_h = 44.0;
    let cmd_h = 44.0;
    let status_h = 28.0;
    let strip_h = if search_strip_visible { 36.0 } else { 0.0 };

    let mut y = 0.0;
    r.tab_bar = RectF::new(0.0, y, w, y + tab_h);
    y += tab_h;

    r.nav_bar = RectF::new(0.0, y, w, y + nav_h);
    y += nav_h;

    r.command_bar = RectF::new(0.0, y, w, y + cmd_h);
    y += cmd_h;

    let body_top = y;
    let body_bottom = if h - status_h > body_top {
        h - status_h
    } else {
        body_top
    };
    r.status_bar = RectF::new(0.0, body_bottom, w, h);

    let mut left_x = 0.0;
    if sidebar_visible && w >= 520.0 {
        let mut sb_w = sidebar_width_dip.clamp(180.0, 360.0);
        if sb_w > w * 0.40 {
            sb_w = w * 0.40;
        }
        r.sidebar = RectF::new(0.0, body_top, sb_w, body_bottom);
        r.sidebar_splitter = RectF::new(sb_w - 2.0, body_top, sb_w + 3.0, body_bottom);
        left_x = sb_w;
    } else {
        r.sidebar = RectF::new(0.0, body_top, 0.0, body_bottom);
        r.sidebar_splitter = RectF::default();
    }

    let mut right_x = w;
    if inspector_visible && (w - left_x) >= 560.0 {
        let mut insp_w = inspector_width_dip.clamp(260.0, 440.0);
        if insp_w > (w - left_x) * 0.45 {
            insp_w = (w - left_x) * 0.45;
        }
        right_x = w - insp_w;
        r.inspector = RectF::new(right_x, body_top, w, body_bottom);
        r.inspector_splitter = RectF::new(right_x - 3.0, body_top, right_x + 2.0, body_bottom);
    } else {
        r.inspector = RectF::new(w, body_top, w, body_bottom);
        r.inspector_splitter = RectF::default();
    }

    let mut content_top = body_top;
    if strip_h > 0.0 && (body_bottom - body_top) > strip_h {
        r.search_strip = RectF::new(left_x, body_top, right_x, body_top + strip_h);
        content_top = body_top + strip_h;
    } else {
        r.search_strip = RectF::new(left_x, body_top, right_x, body_top);
    }

    r.content = RectF::new(left_x, content_top, right_x, body_bottom);
    r
}

/// Converts a path to its Win32 extended-length form (`\\?\` / `\\?\UNC\`), normalizing `/` -> `\`.
#[must_use]
pub fn extended_length_path(path: &str) -> String {
    let normalized = path.replace('/', "\\");
    if normalized.starts_with("\\\\?\\") || normalized.starts_with("\\\\.\\") {
        return normalized;
    }
    if let Some(rest) = normalized.strip_prefix("\\\\") {
        return format!("\\\\?\\UNC\\{rest}");
    }
    let bytes = normalized.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\' {
        return format!("\\\\?\\{normalized}");
    }
    normalized
}

/// Strips `\\?\` or `\\?\UNC\` extended-length prefixes for Shell parsing APIs.
#[must_use]
pub fn strip_extended_length_prefix(path: &str) -> String {
    let normalized = path.replace('/', "\\");
    if let Some(rest) = strip_windows_path_prefix(&normalized, "\\\\?\\UNC\\") {
        return format!("\\\\{rest}");
    }
    if let Some(rest) = normalized.strip_prefix("\\\\?\\") {
        return rest.to_owned();
    }
    normalized
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EngineConnectionState {
    #[default]
    Starting,
    Connected,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineStatusPresentation {
    pub text: &'static str,
    pub privileged_path_active: bool,
    pub compact_text: &'static str,
}

#[must_use]
pub const fn get_engine_status_presentation(
    state: EngineConnectionState,
    privileged_path_active: bool,
) -> EngineStatusPresentation {
    match state {
        EngineConnectionState::Connected => {
            if privileged_path_active {
                EngineStatusPresentation {
                    text: "Instant search: enabled",
                    privileged_path_active: true,
                    compact_text: "Indexed search",
                }
            } else {
                EngineStatusPresentation {
                    text: "Instant search: basic (degraded mode)",
                    privileged_path_active: false,
                    compact_text: "Basic search (degraded)",
                }
            }
        }
        EngineConnectionState::Starting => EngineStatusPresentation {
            text: "Starting engine…",
            privileged_path_active: false,
            compact_text: "Starting engine…",
        },
        EngineConnectionState::Unavailable => EngineStatusPresentation {
            text: "Engine unavailable — click to retry",
            privileged_path_active: false,
            compact_text: "Engine unavailable · Retry",
        },
    }
}
