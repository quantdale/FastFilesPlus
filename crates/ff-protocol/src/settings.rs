//! Settings schema, strict custom JSON parser, and atomic persistence.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::win32_io::{
    append_atomic_log_line_with_rotation, file_api_path, get_drive_type, get_environment_variable,
    get_logical_drives, path_is_missing, write_bytes_atomically,
};
use crate::windows_path::windows_path_equal;

pub const K_MAX_SETTINGS_BYTES: usize = 1024 * 1024;
const K_MAX_SETTINGS_LOG_BYTES: u64 = 1024 * 1024;
pub const K_MAX_JSON_DEPTH: usize = 64;
const DRIVE_FIXED: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemePreference {
    Light,
    Dark,
    #[default]
    FollowSystem,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DensityPreference {
    #[default]
    Compact,
    Comfortable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BrowseViewMode {
    #[default]
    Columns,
    Details,
    Grid,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DirectoryRule {
    pub path: String,
    pub include: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeSetting {
    pub key: String,
    pub enabled: bool,
    pub rules: Vec<DirectoryRule>,
}

impl VolumeSetting {
    /// The stored setting for a drive, or an unrestricted one when there is none.
    #[must_use]
    pub fn for_drive(settings: &[Self], drive_letter: char) -> Self {
        let key = format!("{}:", drive_letter.to_ascii_uppercase());
        settings
            .iter()
            .find(|s| {
                s.key
                    .trim_end_matches(['\\', '/'])
                    .eq_ignore_ascii_case(&key)
            })
            .cloned()
            .unwrap_or(Self {
                key,
                enabled: true,
                rules: Vec::new(),
            })
    }

    /// This setting without the exclusions Windows' own folders get by default.
    ///
    /// Those only keep noise out of search results. The index still holds the folders, so the
    /// Recycle Bin counts as used space and a restored folder can be found at once.
    #[must_use]
    pub fn without_system_folder_rules(&self) -> Self {
        let mut out = self.clone();
        out.rules.retain(|rule| {
            let path = rule.path.trim_end_matches(['\\', '/']);
            rule.include
                || !path.split_once('\\').is_some_and(|(drive, rest)| {
                    drive.len() == 2
                        && drive.ends_with(':')
                        && K_SYSTEM_FOLDERS
                            .iter()
                            .any(|name| rest.eq_ignore_ascii_case(name))
                })
        });
        out
    }
}

/// Folders Windows keeps on every drive, excluded from search by [`default_settings`].
const K_SYSTEM_FOLDERS: [&str; 2] = ["$Recycle.Bin", "System Volume Information"];

impl Default for VolumeSetting {
    fn default() -> Self {
        Self {
            key: String::new(),
            enabled: true,
            rules: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub schema_version: u32,
    pub indexing: Vec<VolumeSetting>,
    pub default_search_scope: String,
    pub retain_search_history: bool,
    pub theme: ThemePreference,
    pub density: DensityPreference,
    pub default_view_mode: BrowseViewMode,
    pub startup_location: String,
    pub restore_previous_session: bool,
    pub show_hidden_files: bool,
    pub folders_first: bool,
    pub natural_sort: bool,
    pub preferred_terminal: String,
    pub preview_enabled: bool,
    pub max_auto_preview_bytes: u64,
    pub vacuum_interval_hours: u64,
    pub vacuum_size_growth_percent: u64,
    pub storage_categories: Vec<(String, String)>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            schema_version: 1,
            indexing: Vec::new(),
            default_search_scope: "Everywhere".to_owned(),
            retain_search_history: true,
            theme: ThemePreference::FollowSystem,
            density: DensityPreference::Compact,
            default_view_mode: BrowseViewMode::Columns,
            startup_location: "This PC".to_owned(),
            restore_previous_session: true,
            show_hidden_files: false,
            folders_first: true,
            natural_sort: true,
            preferred_terminal: "Auto".to_owned(),
            preview_enabled: true,
            max_auto_preview_bytes: 16 * 1024 * 1024,
            vacuum_interval_hours: 24,
            vacuum_size_growth_percent: 10,
            storage_categories: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsSaveError {
    MissingPath,
    SerializationFailed,
    WriteFailed,
    /// The existing file could not be read, so replacing it could lose settings.
    ReadFailed,
}

/// Field-level delta applied atomically against the latest committed settings on disk
/// under a serialized process-wide write lock (E1).
///
/// Conflict policy: disjoint fields from overlapping windows always merge cleanly;
/// when two writers modify the exact same field, the later serialized commit wins
/// for that field while preserving every unrelated field from earlier commits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SettingsPatch {
    pub indexing: Option<Vec<VolumeSetting>>,
    pub default_search_scope: Option<String>,
    pub retain_search_history: Option<bool>,
    pub theme: Option<ThemePreference>,
    pub density: Option<DensityPreference>,
    pub default_view_mode: Option<BrowseViewMode>,
    pub startup_location: Option<String>,
    pub restore_previous_session: Option<bool>,
    pub show_hidden_files: Option<bool>,
    pub folders_first: Option<bool>,
    pub natural_sort: Option<bool>,
    pub preferred_terminal: Option<String>,
    pub preview_enabled: Option<bool>,
    pub max_auto_preview_bytes: Option<u64>,
    pub vacuum_interval_hours: Option<u64>,
    pub vacuum_size_growth_percent: Option<u64>,
    pub storage_categories: Option<Vec<(String, String)>>,
}

impl SettingsPatch {
    /// Computes the minimal field-level patch transforming `base` into `draft`.
    #[must_use]
    pub fn diff(base: &Settings, draft: &Settings) -> Self {
        Self {
            indexing: (base.indexing != draft.indexing).then(|| draft.indexing.clone()),
            default_search_scope: (base.default_search_scope != draft.default_search_scope)
                .then(|| draft.default_search_scope.clone()),
            retain_search_history: (base.retain_search_history != draft.retain_search_history)
                .then_some(draft.retain_search_history),
            theme: (base.theme != draft.theme).then_some(draft.theme),
            density: (base.density != draft.density).then_some(draft.density),
            default_view_mode: (base.default_view_mode != draft.default_view_mode)
                .then_some(draft.default_view_mode),
            startup_location: (base.startup_location != draft.startup_location)
                .then(|| draft.startup_location.clone()),
            restore_previous_session: (base.restore_previous_session
                != draft.restore_previous_session)
                .then_some(draft.restore_previous_session),
            show_hidden_files: (base.show_hidden_files != draft.show_hidden_files)
                .then_some(draft.show_hidden_files),
            folders_first: (base.folders_first != draft.folders_first)
                .then_some(draft.folders_first),
            natural_sort: (base.natural_sort != draft.natural_sort).then_some(draft.natural_sort),
            preferred_terminal: (base.preferred_terminal != draft.preferred_terminal)
                .then(|| draft.preferred_terminal.clone()),
            preview_enabled: (base.preview_enabled != draft.preview_enabled)
                .then_some(draft.preview_enabled),
            max_auto_preview_bytes: (base.max_auto_preview_bytes != draft.max_auto_preview_bytes)
                .then_some(draft.max_auto_preview_bytes),
            vacuum_interval_hours: (base.vacuum_interval_hours != draft.vacuum_interval_hours)
                .then_some(draft.vacuum_interval_hours),
            vacuum_size_growth_percent: (base.vacuum_size_growth_percent
                != draft.vacuum_size_growth_percent)
                .then_some(draft.vacuum_size_growth_percent),
            storage_categories: (base.storage_categories != draft.storage_categories)
                .then(|| draft.storage_categories.clone()),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.indexing.is_none()
            && self.default_search_scope.is_none()
            && self.retain_search_history.is_none()
            && self.theme.is_none()
            && self.density.is_none()
            && self.default_view_mode.is_none()
            && self.startup_location.is_none()
            && self.restore_previous_session.is_none()
            && self.show_hidden_files.is_none()
            && self.folders_first.is_none()
            && self.natural_sort.is_none()
            && self.preferred_terminal.is_none()
            && self.preview_enabled.is_none()
            && self.max_auto_preview_bytes.is_none()
            && self.vacuum_interval_hours.is_none()
            && self.vacuum_size_growth_percent.is_none()
            && self.storage_categories.is_none()
    }

    #[must_use]
    pub const fn indexing_changed(&self) -> bool {
        self.indexing.is_some()
    }

    #[must_use]
    pub const fn storage_categories_changed(&self) -> bool {
        self.storage_categories.is_some()
    }

    pub fn apply_to(&self, target: &mut Settings) {
        if let Some(ref v) = self.indexing {
            target.indexing = v.clone();
        }
        if let Some(ref v) = self.default_search_scope {
            target.default_search_scope = v.clone();
        }
        if let Some(v) = self.retain_search_history {
            target.retain_search_history = v;
        }
        if let Some(v) = self.theme {
            target.theme = v;
        }
        if let Some(v) = self.density {
            target.density = v;
        }
        if let Some(v) = self.default_view_mode {
            target.default_view_mode = v;
        }
        if let Some(ref v) = self.startup_location {
            target.startup_location = v.clone();
        }
        if let Some(v) = self.restore_previous_session {
            target.restore_previous_session = v;
        }
        if let Some(v) = self.show_hidden_files {
            target.show_hidden_files = v;
        }
        if let Some(v) = self.folders_first {
            target.folders_first = v;
        }
        if let Some(v) = self.natural_sort {
            target.natural_sort = v;
        }
        if let Some(ref v) = self.preferred_terminal {
            target.preferred_terminal = v.clone();
        }
        if let Some(v) = self.preview_enabled {
            target.preview_enabled = v;
        }
        if let Some(v) = self.max_auto_preview_bytes {
            target.max_auto_preview_bytes = v;
        }
        if let Some(v) = self.vacuum_interval_hours {
            target.vacuum_interval_hours = v;
        }
        if let Some(v) = self.vacuum_size_growth_percent {
            target.vacuum_size_growth_percent = v;
        }
        if let Some(ref v) = self.storage_categories {
            target.storage_categories = v.clone();
        }
    }
}

static SETTINGS_WRITE_LOCK: Mutex<()> = Mutex::new(());
static SETTINGS_COMMIT_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Monotonic counter incremented on every successful settings persistence commit.
#[must_use]
pub fn settings_commit_generation() -> u64 {
    SETTINGS_COMMIT_GENERATION.load(Ordering::Acquire)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyShortcutSettings {
    pub section_present: bool,
    pub valid: bool,
    pub bindings: Vec<(String, String)>,
}

impl Default for LegacyShortcutSettings {
    fn default() -> Self {
        Self {
            section_present: false,
            valid: true,
            bindings: Vec::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Strict custom JSON reader (rejects > 1 MiB, non-UTF8, depth >= 64,
// non-object root, and duplicate object keys including \uXXXX escapes).
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum JsonValue {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

impl JsonValue {
    fn member(&self, name: &str) -> Option<&JsonValue> {
        match self {
            Self::Object(map) => map.get(name),
            _ => None,
        }
    }
}

struct JsonReader<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonReader<'a> {
    fn parse(text: &'a str) -> Option<JsonValue> {
        let mut reader = Self {
            text,
            bytes: text.as_bytes(),
            pos: 0,
        };
        let value = reader.read_value(0)?;
        reader.skip_ws();
        if reader.pos != reader.bytes.len() {
            return None;
        }
        if !matches!(value, JsonValue::Object(_)) {
            return None;
        }
        Some(value)
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn take_byte(&mut self, expected: u8) -> bool {
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn take_literal(&mut self, lit: &[u8]) -> bool {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            true
        } else {
            false
        }
    }

    fn read_hex4(&mut self) -> Option<u16> {
        let slice = self.bytes.get(self.pos..)?.get(..4)?;
        let mut val = 0u16;
        for &b in slice {
            let nibble = match b {
                b'0'..=b'9' => b - b'0',
                b'a'..=b'f' => b - b'a' + 10,
                b'A'..=b'F' => b - b'A' + 10,
                _ => return None,
            };
            val = (val << 4) | u16::from(nibble);
        }
        self.pos += 4;
        Some(val)
    }

    fn read_string(&mut self) -> Option<String> {
        if !self.take_byte(b'"') {
            return None;
        }
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let start = self.pos;
            while let Some(&b) = self.bytes.get(self.pos) {
                if b == b'"' || b == b'\\' || b < 0x20 {
                    break;
                }
                self.pos += 1;
            }
            if self.pos > start {
                // SAFETY/invariant: `self.text` is valid UTF-8 and both `start` and
                // `self.pos` stop only on ASCII bytes (`< 0x80`), which are always
                // valid UTF-8 char boundaries.
                out.push_str(&self.text[start..self.pos]);
            }
            let &b = self.bytes.get(self.pos)?;
            if b == b'"' {
                self.pos += 1;
                return Some(out);
            }
            if b < 0x20 {
                return None;
            }
            self.pos += 1;
            let esc = *self.bytes.get(self.pos)?;
            self.pos += 1;
            match esc {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'/' => out.push('/'),
                b'b' => out.push('\x08'),
                b'f' => out.push('\x0c'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                b'u' => {
                    let u1 = self.read_hex4()?;
                    if (0xD800..=0xDBFF).contains(&u1) {
                        if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                            return None;
                        }
                        self.pos += 2;
                        let u2 = self.read_hex4()?;
                        if !(0xDC00..=0xDFFF).contains(&u2) {
                            return None;
                        }
                        let cp =
                            0x10000 + ((u32::from(u1) - 0xD800) << 10) + (u32::from(u2) - 0xDC00);
                        let ch = char::from_u32(cp)?;
                        out.push(ch);
                    } else if (0xDC00..=0xDFFF).contains(&u1) {
                        return None;
                    } else {
                        let ch = char::from_u32(u32::from(u1))?;
                        out.push(ch);
                    }
                }
                _ => return None,
            }
        }
        None
    }

    fn read_number(&mut self) -> Option<JsonValue> {
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        let first = *self.bytes.get(self.pos)?;
        if !first.is_ascii_digit() {
            return None;
        }
        if first == b'0' {
            self.pos += 1;
        } else {
            while self.bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
                self.pos += 1;
            }
        }
        if self.bytes.get(self.pos) == Some(&b'.') {
            self.pos += 1;
            if !self.bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
                return None;
            }
            while self.bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
                self.pos += 1;
            }
        }
        if matches!(self.bytes.get(self.pos), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !self.bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
                return None;
            }
            while self.bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
                self.pos += 1;
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
        Some(JsonValue::Number(text.to_owned()))
    }

    fn read_value(&mut self, depth: usize) -> Option<JsonValue> {
        self.skip_ws();
        let ch = *self.bytes.get(self.pos)?;
        match ch {
            b'{' => {
                if depth >= K_MAX_JSON_DEPTH {
                    return None;
                }
                self.pos += 1;
                let mut map = BTreeMap::new();
                if self.take_byte(b'}') {
                    return Some(JsonValue::Object(map));
                }
                loop {
                    let key = self.read_string()?;
                    if !self.take_byte(b':') {
                        return None;
                    }
                    let child = self.read_value(depth + 1)?;
                    if map.insert(key, child).is_some() {
                        return None;
                    }
                    if self.take_byte(b'}') {
                        return Some(JsonValue::Object(map));
                    }
                    if !self.take_byte(b',') {
                        return None;
                    }
                }
            }
            b'[' => {
                if depth >= K_MAX_JSON_DEPTH {
                    return None;
                }
                self.pos += 1;
                let mut arr = Vec::new();
                if self.take_byte(b']') {
                    return Some(JsonValue::Array(arr));
                }
                loop {
                    let child = self.read_value(depth + 1)?;
                    arr.push(child);
                    if self.take_byte(b']') {
                        return Some(JsonValue::Array(arr));
                    }
                    if !self.take_byte(b',') {
                        return None;
                    }
                }
            }
            b'"' => Some(JsonValue::String(self.read_string()?)),
            b't' => {
                if self.take_literal(b"true") {
                    Some(JsonValue::Bool(true))
                } else {
                    None
                }
            }
            b'f' => {
                if self.take_literal(b"false") {
                    Some(JsonValue::Bool(false))
                } else {
                    None
                }
            }
            b'n' => {
                if self.take_literal(b"null") {
                    Some(JsonValue::Null)
                } else {
                    None
                }
            }
            _ => self.read_number(),
        }
    }
}

fn string_field(object: &JsonValue, name: &str, out: &mut String, required: bool) -> bool {
    let Some(field) = object.member(name) else {
        return !required;
    };
    match field {
        JsonValue::String(s) => {
            *out = s.clone();
            true
        }
        _ => false,
    }
}

fn bool_field(object: &JsonValue, name: &str, out: &mut bool) -> bool {
    let Some(field) = object.member(name) else {
        return true;
    };
    match field {
        JsonValue::Bool(b) => {
            *out = *b;
            true
        }
        _ => false,
    }
}

fn u64_field(object: &JsonValue, name: &str, out: &mut u64) -> bool {
    let Some(field) = object.member(name) else {
        return true;
    };
    match field {
        JsonValue::Number(text) if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) => {
            let Ok(v) = text.parse::<u64>() else {
                return false;
            };
            *out = v;
            true
        }
        _ => false,
    }
}

fn theme_name(theme: ThemePreference) -> &'static str {
    match theme {
        ThemePreference::Light => "Light",
        ThemePreference::Dark => "Dark",
        ThemePreference::FollowSystem => "Follow-System",
    }
}

fn density_name(density: DensityPreference) -> &'static str {
    match density {
        DensityPreference::Compact => "Compact",
        DensityPreference::Comfortable => "Comfortable",
    }
}

fn view_mode_name(mode: BrowseViewMode) -> &'static str {
    match mode {
        BrowseViewMode::Columns => "Columns",
        BrowseViewMode::Details => "Details",
        BrowseViewMode::Grid => "Grid",
    }
}

fn read_volumes(section: &JsonValue, out: &mut Vec<VolumeSetting>) -> bool {
    let Some(volumes) = section.member("volumes") else {
        return true;
    };
    let JsonValue::Array(elements) = volumes else {
        return false;
    };
    let mut parsed = Vec::with_capacity(elements.len());
    for value in elements {
        let mut volume = VolumeSetting::default();
        if !string_field(value, "key", &mut volume.key, true)
            || volume.key.is_empty()
            || !bool_field(value, "enabled", &mut volume.enabled)
        {
            return false;
        }
        if let Some(rules_val) = value.member("rules") {
            let JsonValue::Array(rule_elements) = rules_val else {
                return false;
            };
            for rv in rule_elements {
                let mut rule = DirectoryRule::default();
                let mut action = String::new();
                if !string_field(rv, "path", &mut rule.path, true)
                    || rule.path.is_empty()
                    || !string_field(rv, "action", &mut action, true)
                    || (action != "include" && action != "exclude")
                {
                    return false;
                }
                rule.include = action == "include";
                volume.rules.push(rule);
            }
        }
        parsed.push(volume);
    }
    *out = parsed;
    true
}

fn read_categories(section: &JsonValue, out: &mut Vec<(String, String)>) -> bool {
    let Some(cats) = section.member("categories") else {
        return true;
    };
    let JsonValue::Array(elements) = cats else {
        return false;
    };
    let mut parsed = Vec::with_capacity(elements.len());
    for value in elements {
        let mut name = String::new();
        let mut extensions = String::new();
        if !string_field(value, "name", &mut name, true)
            || !string_field(value, "extensions", &mut extensions, true)
        {
            return false;
        }
        parsed.push((name, extensions));
    }
    *out = parsed;
    true
}

fn app_directory() -> Option<String> {
    if !crate::user_profile::is_enabled() {
        return None;
    }
    let base = get_environment_variable("LOCALAPPDATA")?;
    let dir = format!("{base}\\FastFiles");
    let _ = std::fs::create_dir_all(file_api_path(&dir));
    Some(dir)
}

fn log_fallback(log_path: Option<&str>, message: &str) {
    let default_path;
    let target = match log_path {
        Some(p) => p,
        None => {
            let Some(app_dir) = app_directory() else {
                return;
            };
            let logs_dir = format!("{app_dir}\\logs");
            let _ = std::fs::create_dir_all(file_api_path(&logs_dir));
            default_path = format!("{logs_dir}\\settings.log");
            &default_path
        }
    };
    if let Some(parent) = Path::new(target).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let line = format!("{message}\n");
    let _ = append_atomic_log_line_with_rotation(target, line.as_bytes(), K_MAX_SETTINGS_LOG_BYTES);
}

struct SettingsInput {
    bytes: Vec<u8>,
    root: Option<JsonValue>,
    complete: bool,
}

fn read_settings_input(path: &str) -> Option<SettingsInput> {
    let mut file = File::open(file_api_path(path)).ok()?;
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    let complete;
    loop {
        let remaining = K_MAX_SETTINGS_BYTES - bytes.len();
        let request = if remaining < chunk.len() {
            remaining + 1
        } else {
            chunk.len()
        };
        match file.read(&mut chunk[..request]) {
            Ok(0) => {
                complete = true;
                break;
            }
            Ok(n) => {
                if n > K_MAX_SETTINGS_BYTES - bytes.len() {
                    return Some(SettingsInput {
                        bytes,
                        root: None,
                        complete: false,
                    });
                }
                bytes.extend_from_slice(&chunk[..n]);
            }
            Err(_) => {
                return Some(SettingsInput {
                    bytes,
                    root: None,
                    complete: false,
                });
            }
        }
    }

    // Some editors save UTF-8 with a byte order mark.
    let text = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    let root = std::str::from_utf8(text).ok().and_then(JsonReader::parse);
    Some(SettingsInput {
        bytes,
        root,
        complete,
    })
}

/// Copies `input` to `<path>.bak` and tells whether the copy exists.
fn preserve_fallback_input(path: &str, input: &SettingsInput, log_path: Option<&str>) -> bool {
    if !input.complete {
        log_fallback(
            log_path,
            "Settings fallback; source retained unchanged; incomplete or oversized input was not copied.",
        );
        return false;
    }
    let bak_path = format!("{path}.bak");
    let preserved = write_bytes_atomically(&bak_path, &input.bytes);
    log_fallback(
        log_path,
        if preserved {
            "Settings fallback; source retained unchanged and snapshot preserved as settings.json.bak."
        } else {
            "Settings fallback; backup failed; source retained unchanged."
        },
    );
    preserved
}

fn apply_parsed_settings(
    root: &JsonValue,
    mut result: Settings,
    log_path: Option<&str>,
) -> (Settings, bool) {
    let mut invalid_section = false;

    let mut version = u64::from(result.schema_version);
    if u64_field(root, "schemaVersion", &mut version) && version <= u64::from(u32::MAX) {
        result.schema_version = version as u32;
    } else {
        invalid_section = true;
        log_fallback(log_path, "Invalid schemaVersion; default version loaded.");
    }

    let mut apply_section = |name: &str, f: &mut dyn FnMut(&JsonValue) -> bool| {
        let Some(val) = root.member(name) else {
            return;
        };
        if !matches!(val, JsonValue::Object(_)) || !f(val) {
            invalid_section = true;
            log_fallback(
                log_path,
                &format!("Invalid {name} settings section; section defaults loaded."),
            );
        }
    };

    apply_section("indexing", &mut |val| {
        read_volumes(val, &mut result.indexing)
    });
    apply_section("appearance", &mut |val| {
        let mut theme = theme_name(result.theme).to_owned();
        let mut density = density_name(result.density).to_owned();
        let mut view_mode = view_mode_name(result.default_view_mode).to_owned();
        if !string_field(val, "theme", &mut theme, false)
            || !string_field(val, "density", &mut density, false)
            || !string_field(val, "viewMode", &mut view_mode, false)
        {
            return false;
        }
        result.theme = match theme.as_str() {
            "Light" => ThemePreference::Light,
            "Dark" => ThemePreference::Dark,
            "Follow-System" => ThemePreference::FollowSystem,
            _ => return false,
        };
        result.density = match density.as_str() {
            "Compact" => DensityPreference::Compact,
            "Comfortable" => DensityPreference::Comfortable,
            _ => return false,
        };
        result.default_view_mode = match view_mode.as_str() {
            "Columns" => BrowseViewMode::Columns,
            "Details" => BrowseViewMode::Details,
            "Grid" => BrowseViewMode::Grid,
            _ => return false,
        };
        true
    });
    apply_section("search", &mut |val| {
        let mut scope = result.default_search_scope.clone();
        let mut retain = result.retain_search_history;
        if !string_field(val, "defaultSearchScope", &mut scope, false)
            || !bool_field(val, "retainSearchHistory", &mut retain)
        {
            return false;
        }
        result.default_search_scope = scope;
        result.retain_search_history = retain;
        true
    });
    apply_section("navigation", &mut |val| {
        let mut location = result.startup_location.clone();
        let mut restore = result.restore_previous_session;
        let mut show_hidden = result.show_hidden_files;
        let mut folders_first = result.folders_first;
        let mut natural_sort = result.natural_sort;
        let mut terminal = result.preferred_terminal.clone();
        if !string_field(val, "startupLocation", &mut location, false)
            || !bool_field(val, "restorePreviousSession", &mut restore)
            || !bool_field(val, "showHiddenFiles", &mut show_hidden)
            || !bool_field(val, "foldersFirst", &mut folders_first)
            || !bool_field(val, "naturalSort", &mut natural_sort)
            || !string_field(val, "preferredTerminal", &mut terminal, false)
        {
            return false;
        }
        result.startup_location = location;
        result.restore_previous_session = restore;
        result.show_hidden_files = show_hidden;
        result.folders_first = folders_first;
        result.natural_sort = natural_sort;
        result.preferred_terminal = terminal;
        true
    });
    apply_section("preview", &mut |val| {
        let mut enabled = result.preview_enabled;
        let mut max_bytes = result.max_auto_preview_bytes;
        if !bool_field(val, "previewEnabled", &mut enabled)
            || !u64_field(val, "maxAutoPreviewBytes", &mut max_bytes)
        {
            return false;
        }
        result.preview_enabled = enabled;
        result.max_auto_preview_bytes = max_bytes;
        true
    });
    apply_section("maintenance", &mut |val| {
        let mut interval = result.vacuum_interval_hours;
        let mut growth = result.vacuum_size_growth_percent;
        if !u64_field(val, "vacuumIntervalHours", &mut interval)
            || !u64_field(val, "vacuumSizeGrowthPercent", &mut growth)
        {
            return false;
        }
        result.vacuum_interval_hours = interval;
        result.vacuum_size_growth_percent = growth;
        true
    });
    apply_section("storage-analysis", &mut |val| {
        read_categories(val, &mut result.storage_categories)
    });

    (result, invalid_section)
}

fn json_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04X}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

#[must_use]
pub fn serialize_settings(settings: &Settings) -> Option<String> {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = write!(
        out,
        "{{\n  \"schemaVersion\": {},\n  \"indexing\": {{\"volumes\": [",
        settings.schema_version
    );
    for (i, volume) in settings.indexing.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"key\":\"{}\",\"enabled\":{},\"rules\":[",
            json_escape(&volume.key),
            volume.enabled
        );
        for (j, rule) in volume.rules.iter().enumerate() {
            if j > 0 {
                out.push(',');
            }
            let action = if rule.include { "include" } else { "exclude" };
            let _ = write!(
                out,
                "{{\"path\":\"{}\",\"action\":\"{}\"}}",
                json_escape(&rule.path),
                action
            );
        }
        out.push_str("]}");
    }
    let _ = write!(
        out,
        "]}},\n  \"search\": {{\"defaultSearchScope\":\"{}\",\"retainSearchHistory\":{}}},\n  \"appearance\": {{\"theme\":\"{}\",\"density\":\"{}\",\"viewMode\":\"{}\"}},\n  \"navigation\": {{\"startupLocation\":\"{}\",\"restorePreviousSession\":{},\"showHiddenFiles\":{},\"foldersFirst\":{},\"naturalSort\":{},\"preferredTerminal\":\"{}\"}},\n  \"preview\": {{\"previewEnabled\":{},\"maxAutoPreviewBytes\":{}}},\n  \"maintenance\": {{\"vacuumIntervalHours\":{},\"vacuumSizeGrowthPercent\":{}}},\n  \"storage-analysis\": {{\"categories\":[",
        json_escape(&settings.default_search_scope),
        settings.retain_search_history,
        theme_name(settings.theme),
        density_name(settings.density),
        view_mode_name(settings.default_view_mode),
        json_escape(&settings.startup_location),
        settings.restore_previous_session,
        settings.show_hidden_files,
        settings.folders_first,
        settings.natural_sort,
        json_escape(&settings.preferred_terminal),
        settings.preview_enabled,
        settings.max_auto_preview_bytes,
        settings.vacuum_interval_hours,
        settings.vacuum_size_growth_percent,
    );
    for (i, (name, exts)) in settings.storage_categories.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"name\":\"{}\",\"extensions\":\"{}\"}}",
            json_escape(name),
            json_escape(exts)
        );
    }
    out.push_str("]}\n}\n");
    if out.len() > K_MAX_SETTINGS_BYTES {
        return None;
    }
    Some(out)
}

#[must_use]
pub fn settings_path() -> Option<String> {
    app_directory().map(|d| format!("{d}\\settings.json"))
}

#[must_use]
pub fn shortcut_settings_path() -> Option<String> {
    app_directory().map(|d| format!("{d}\\shortcuts.json"))
}

/// Pinned folders, recent folders, open tabs and window position.
#[must_use]
pub fn workspace_path() -> Option<String> {
    app_directory().map(|d| format!("{d}\\workspace.json"))
}

/// Folder that holds the diagnostic logs of the user's processes.
#[must_use]
pub fn logs_directory() -> Option<String> {
    app_directory().map(|d| format!("{d}\\logs"))
}

/// Replaces `path` with `document` so that a crash leaves the old or the new file, never a part.
#[must_use]
pub fn write_document_atomically(path: &str, document: &str) -> bool {
    write_bytes_atomically(path, document.as_bytes())
}

#[must_use]
pub fn default_settings() -> Settings {
    let mut settings = Settings::default();
    let drives = get_logical_drives();
    for idx in 0..26u32 {
        let bit = 1u32 << idx;
        if (drives & bit) == 0 {
            continue;
        }
        let letter = (b'A' + idx as u8) as char;
        let root = format!("{letter}:\\");
        if get_drive_type(&root) != DRIVE_FIXED {
            continue;
        }
        settings.indexing.push(VolumeSetting {
            key: root.clone(),
            enabled: true,
            rules: K_SYSTEM_FOLDERS
                .iter()
                .map(|name| DirectoryRule {
                    path: format!("{root}{name}"),
                    include: false,
                })
                .collect(),
        });
    }
    settings.storage_categories = vec![
        ("Documents".to_owned(), ".doc;.docx;.pdf;.txt".to_owned()),
        ("Images".to_owned(), ".png;.jpg;.jpeg;.gif".to_owned()),
    ];
    settings
}

/// Parses settings JSON bytes strictly, returning `(settings, root_valid, invalid_section)`.
#[must_use]
pub fn parse_settings_bytes(bytes: &[u8], defaults: Settings) -> (Settings, bool, bool) {
    if bytes.len() > K_MAX_SETTINGS_BYTES {
        return (defaults, false, false);
    }
    let Some(root) = std::str::from_utf8(bytes).ok().and_then(JsonReader::parse) else {
        return (defaults, false, false);
    };
    let (settings, invalid_section) = apply_parsed_settings(&root, defaults, None);
    (settings, true, invalid_section)
}

#[must_use]
pub fn load_settings_from_path(
    path: &str,
    preserve_corrupt_file: bool,
    log_path: Option<&str>,
) -> Settings {
    let defaults = default_settings();
    let Some(input) = read_settings_input(path) else {
        if preserve_corrupt_file && path_is_missing(path) {
            let _ = save_settings_to_path(&defaults, path);
        }
        return defaults;
    };
    let Some(ref root) = input.root else {
        if preserve_corrupt_file {
            let _ = preserve_fallback_input(path, &input, log_path);
        } else {
            log_fallback(
                log_path,
                "Settings parse failed; defaults loaded; source retained unchanged.",
            );
        }
        return defaults;
    };
    let (result, invalid_section) = apply_parsed_settings(root, defaults, log_path);
    if invalid_section && preserve_corrupt_file {
        let _ = preserve_fallback_input(path, &input, log_path);
    }
    result
}

/// Loads the settings a commit builds on. Unlike [`load_settings_from_path`] it does not pass
/// defaults off as the stored settings, because the commit then replaces the file with them.
fn load_settings_for_commit(path: &str) -> Result<Settings, SettingsSaveError> {
    let defaults = default_settings();
    let Some(input) = read_settings_input(path) else {
        return if path_is_missing(path) {
            Ok(defaults)
        } else if Path::new(path).is_dir() {
            Err(SettingsSaveError::WriteFailed)
        } else {
            Err(SettingsSaveError::ReadFailed)
        };
    };
    if !input.complete {
        return Err(SettingsSaveError::ReadFailed);
    }
    let (settings, damaged) = match input.root {
        Some(ref root) => apply_parsed_settings(root, defaults, None),
        None => (defaults, true),
    };
    if damaged && !preserve_fallback_input(path, &input, None) {
        return Err(SettingsSaveError::WriteFailed);
    }
    Ok(settings)
}

#[must_use]
pub fn load_settings(preserve_corrupt_file: bool) -> Settings {
    let Some(path) = settings_path() else {
        return default_settings();
    };
    load_settings_from_path(&path, preserve_corrupt_file, None)
}

#[must_use]
pub fn load_legacy_shortcut_settings_from_path(path: &str) -> LegacyShortcutSettings {
    let mut result = LegacyShortcutSettings::default();
    let Some(input) = read_settings_input(path) else {
        return result;
    };
    let Some(ref root) = input.root else {
        result.valid = false;
        return result;
    };
    let Some(section) = root.member("shortcuts") else {
        return result;
    };
    result.section_present = true;
    let Some(JsonValue::Array(elements)) = section.member("bindings") else {
        result.valid = false;
        return result;
    };
    for value in elements {
        let mut command = String::new();
        let mut binding = String::new();
        if !string_field(value, "command", &mut command, true)
            || !string_field(value, "binding", &mut binding, true)
        {
            result.valid = false;
            continue;
        }
        result.bindings.push((command, binding));
    }
    result
}

#[must_use]
pub fn load_legacy_shortcut_settings() -> LegacyShortcutSettings {
    let Some(path) = settings_path() else {
        return LegacyShortcutSettings::default();
    };
    load_legacy_shortcut_settings_from_path(&path)
}

fn write_serialized_settings_unlocked(
    settings: &Settings,
    path: &str,
) -> Result<(), SettingsSaveError> {
    let Some(text) = serialize_settings(settings) else {
        return Err(SettingsSaveError::SerializationFailed);
    };
    if let Some(parent) = Path::new(path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if write_bytes_atomically(path, text.as_bytes()) {
        SETTINGS_COMMIT_GENERATION.fetch_add(1, Ordering::AcqRel);
        Ok(())
    } else {
        Err(SettingsSaveError::WriteFailed)
    }
}

/// Serializes and atomically commits ONLY the fields specified in `patch` onto the
/// latest committed settings stored at `path`, preserving unrelated newer values
/// written by other windows (E1).
///
/// A file that cannot be read is left alone. One that is damaged is first copied to `<path>.bak`.
pub fn commit_settings_patch_to_path(
    patch: &SettingsPatch,
    path: &str,
) -> Result<Settings, SettingsSaveError> {
    let _guard = SETTINGS_WRITE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if patch.is_empty() {
        return Ok(load_settings_from_path(path, false, None));
    }
    let mut current = load_settings_for_commit(path)?;
    patch.apply_to(&mut current);
    write_serialized_settings_unlocked(&current, path)?;
    Ok(current)
}

/// Commits `patch` to the default user settings path.
pub fn commit_settings_patch(patch: &SettingsPatch) -> Result<Settings, SettingsSaveError> {
    let Some(path) = settings_path() else {
        return Err(SettingsSaveError::MissingPath);
    };
    commit_settings_patch_to_path(patch, &path)
}

/// Computes `SettingsPatch::diff(base, draft)` and commits only the changed fields to `path`.
pub fn commit_settings_diff_to_path(
    base: &Settings,
    draft: &Settings,
    path: &str,
) -> Result<Settings, SettingsSaveError> {
    let patch = SettingsPatch::diff(base, draft);
    commit_settings_patch_to_path(&patch, path)
}

/// Computes `SettingsPatch::diff(base, draft)` and commits only the changed fields to the default path.
pub fn commit_settings_diff(
    base: &Settings,
    draft: &Settings,
) -> Result<Settings, SettingsSaveError> {
    let Some(path) = settings_path() else {
        return Err(SettingsSaveError::MissingPath);
    };
    commit_settings_diff_to_path(base, draft, &path)
}

#[must_use]
pub fn save_settings_to_path(settings: &Settings, path: &str) -> bool {
    let _guard = SETTINGS_WRITE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    write_serialized_settings_unlocked(settings, path).is_ok()
}

#[must_use]
pub fn save_settings(settings: &Settings) -> bool {
    let Some(path) = settings_path() else {
        return false;
    };
    save_settings_to_path(settings, &path)
}

#[must_use]
pub fn reset_settings() -> bool {
    save_settings(&default_settings())
}

#[must_use]
pub fn is_path_included(volume: &VolumeSetting, canonical_path: &str) -> bool {
    if !volume.enabled {
        return false;
    }
    let mut included = true;
    let mut longest = 0usize;
    for rule in &volume.rules {
        let rule_path = rule.path.trim_end_matches(['\\', '/']);
        if rule_path.is_empty()
            || rule_path.len() < longest
            || canonical_path.len() < rule_path.len()
        {
            continue;
        }
        if !canonical_path.is_char_boundary(rule_path.len()) {
            continue;
        }
        let rest = &canonical_path[rule_path.len()..];
        let component_boundary = rest.is_empty() || rest.starts_with('\\') || rest.starts_with('/');
        if component_boundary && windows_path_equal(&canonical_path[..rule_path.len()], rule_path) {
            longest = rule_path.len();
            included = rule.include;
        }
    }
    included
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn a_drive_finds_its_setting_however_the_key_is_written() {
        let stored = |key: &str| VolumeSetting {
            key: key.to_owned(),
            enabled: false,
            rules: Vec::new(),
        };
        for key in [r"C:\", "C:", "c:/", r"c:\"] {
            let settings = [stored(r"D:\"), stored(key)];
            assert_eq!(VolumeSetting::for_drive(&settings, 'C'), stored(key));
            assert_eq!(VolumeSetting::for_drive(&settings, 'c'), stored(key));
        }
        let unknown = VolumeSetting::for_drive(&[stored(r"D:\")], 'C');
        assert_eq!((unknown.key.as_str(), unknown.enabled), ("C:", true));
    }

    #[test]
    fn default_rules_cover_only_system_folders() {
        for volume in default_settings().indexing {
            assert_eq!(volume.rules.len(), 2);
            assert!(volume.without_system_folder_rules().rules.is_empty());
        }
        let mut own = VolumeSetting {
            key: r"C:\".to_owned(),
            enabled: true,
            rules: vec![DirectoryRule {
                path: r"C:\Work\$Recycle.Bin".to_owned(),
                include: false,
            }],
        };
        assert_eq!(own.without_system_folder_rules(), own);
        own.rules[0].path = r"c:\$RECYCLE.BIN\".to_owned();
        assert!(own.without_system_folder_rules().rules.is_empty());
    }

    #[test]
    fn longest_prefix_wins_include_exclude_rules() {
        let mut vol = VolumeSetting {
            key: r"C:\".to_owned(),
            enabled: true,
            rules: vec![
                DirectoryRule {
                    path: r"C:\Build".to_owned(),
                    include: false,
                },
                DirectoryRule {
                    path: r"C:\Build\Keep\".to_owned(),
                    include: true,
                },
                DirectoryRule {
                    path: r"C:\Build\Keep\Tmp".to_owned(),
                    include: false,
                },
            ],
        };
        assert!(is_path_included(&vol, r"C:\Docs\a.txt"));
        assert!(!is_path_included(&vol, r"C:\Build\obj.o"));
        assert!(is_path_included(&vol, r"C:\Build\Keep\artifact.exe"));
        assert!(!is_path_included(&vol, r"C:\Build\Keep\Tmp\junk.bin"));
        assert!(is_path_included(&vol, r"C:\Builder\tool.exe"));

        vol.enabled = false;
        assert!(!is_path_included(&vol, r"C:\Build\Keep\artifact.exe"));
    }

    #[test]
    fn strict_json_rejects_duplicates_unicode_aliases_and_depth_64() {
        // Duplicate literal keys rejected
        let (_, valid, _) = parse_settings_bytes(
            br#"{"schemaVersion":1,"schemaVersion":2}"#,
            Settings::default(),
        );
        assert!(!valid);

        // Duplicate key via \uXXXX escape rejected
        let (_, valid, _) = parse_settings_bytes(
            br#"{"schemaVersion":1,"\u0073chemaVersion":2}"#,
            Settings::default(),
        );
        assert!(!valid);

        // Surrogate pair key duplicate rejected
        let (_, valid, _) = parse_settings_bytes(
            "{\"\\uD83D\\uDE00\":1,\"\u{1F600}\":2}".as_bytes(),
            Settings::default(),
        );
        assert!(!valid);

        // Non-object root rejected
        let (_, valid, _) = parse_settings_bytes(b"[1, 2, 3]", Settings::default());
        assert!(!valid);

        // Invalid UTF-8 rejected
        let (_, valid, _) = parse_settings_bytes(b"{\"a\": \"\xFF\"}", Settings::default());
        assert!(!valid);

        // Over 1 MiB rejected
        let huge = vec![b' '; K_MAX_SETTINGS_BYTES + 1];
        let (_, valid, _) = parse_settings_bytes(&huge, Settings::default());
        assert!(!valid);

        // Nesting depth == 64 containers allowed, 65th container rejected (depth >= 64).
        let mut ok_nest = String::new();
        for _ in 0..64 {
            ok_nest.push_str("{\"a\":");
        }
        ok_nest.push('1');
        for _ in 0..64 {
            ok_nest.push('}');
        }
        let (_, valid, _) = parse_settings_bytes(ok_nest.as_bytes(), Settings::default());
        assert!(valid);

        let mut too_deep = String::new();
        for _ in 0..65 {
            too_deep.push_str("{\"a\":");
        }
        too_deep.push('1');
        for _ in 0..65 {
            too_deep.push('}');
        }
        let (_, valid, _) = parse_settings_bytes(too_deep.as_bytes(), Settings::default());
        assert!(!valid);
    }

    #[test]
    fn independent_section_fallback_and_atomic_bak_preservation() {
        let dir = TempDir::new().unwrap();
        let settings_file = dir.path().join("settings.json");
        let log_file = dir.path().join("settings.log");
        let settings_str = settings_file.to_string_lossy().into_owned();
        let log_str = log_file.to_string_lossy().into_owned();

        // Write valid appearance + invalid search section
        let content = br#"{
  "schemaVersion": 1,
  "appearance": {"theme": "Dark", "density": "Comfortable", "viewMode": "Grid"},
  "search": {"retainSearchHistory": "not-a-bool"}
}"#;
        std::fs::write(&settings_file, content).unwrap();

        let loaded = load_settings_from_path(&settings_str, true, Some(&log_str));
        assert_eq!(loaded.theme, ThemePreference::Dark);
        assert_eq!(loaded.density, DensityPreference::Comfortable);
        assert_eq!(loaded.default_view_mode, BrowseViewMode::Grid);
        // Invalid search section fell back to default
        assert!(loaded.retain_search_history);
        // Original retained unchanged, .bak preserved
        assert_eq!(std::fs::read(&settings_file).unwrap(), content);
        let bak_path = dir.path().join("settings.json.bak");
        assert_eq!(std::fs::read(&bak_path).unwrap(), content);

        // Save and reload round-trip
        assert!(save_settings_to_path(&loaded, &settings_str));
        let reloaded = load_settings_from_path(&settings_str, false, Some(&log_str));
        assert_eq!(reloaded.theme, ThemePreference::Dark);
        assert_eq!(reloaded.default_view_mode, BrowseViewMode::Grid);
    }

    #[test]
    fn e1_patch_merge_preserves_disjoint_window_commits_and_reports_errors() {
        let dir = TempDir::new().unwrap();
        let settings_file = dir.path().join("settings.json");
        let settings_str = settings_file.to_string_lossy().into_owned();

        let base = default_settings();
        assert!(save_settings_to_path(&base, &settings_str));
        let gen0 = settings_commit_generation();

        // Window A and Window B both start from `base`.
        // Window A changes theme -> Dark, folders_first -> false, storage_categories -> custom.
        let mut win_a = base.clone();
        win_a.theme = ThemePreference::Dark;
        win_a.folders_first = false;
        win_a.storage_categories = vec![("Code".to_owned(), ".rs;.toml".to_owned())];
        let committed_a = commit_settings_diff_to_path(&base, &win_a, &settings_str)
            .expect("Window A commit succeeds");
        assert_eq!(committed_a.theme, ThemePreference::Dark);
        assert!(!committed_a.folders_first);
        assert!(settings_commit_generation() > gen0);

        // Stale Window B (still holding `base`!) changes ONLY `show_hidden_files` and `preferred_terminal`.
        let mut win_b = base.clone();
        win_b.show_hidden_files = true;
        win_b.preferred_terminal = "PowerShell".to_owned();
        let committed_b = commit_settings_diff_to_path(&base, &win_b, &settings_str)
            .expect("Window B commit succeeds");

        // Disjoint fields from Window A MUST survive Window B's stale commit!
        assert_eq!(committed_b.theme, ThemePreference::Dark);
        assert!(!committed_b.folders_first);
        assert_eq!(
            committed_b.storage_categories,
            vec![("Code".to_owned(), ".rs;.toml".to_owned())]
        );
        // Window B's own changes MUST also be committed!
        assert!(committed_b.show_hidden_files);
        assert_eq!(committed_b.preferred_terminal, "PowerShell");

        // Conflicting edit on the same field (`theme`) follows deterministic last-commit-wins
        // while still keeping every other field intact.
        let conflict_patch = SettingsPatch {
            theme: Some(ThemePreference::Light),
            ..Default::default()
        };
        let committed_c =
            commit_settings_patch_to_path(&conflict_patch, &settings_str).expect("conflict commit");
        assert_eq!(committed_c.theme, ThemePreference::Light);
        assert!(committed_c.show_hidden_files);
        assert!(!committed_c.folders_first);
        assert_eq!(committed_c.preferred_terminal, "PowerShell");

        // Serialization failure (> 1 MiB) returns SerializationFailed and preserves existing file!
        let oversized_patch = SettingsPatch {
            startup_location: Some("X".repeat(K_MAX_SETTINGS_BYTES + 32)),
            ..Default::default()
        };
        assert_eq!(
            commit_settings_patch_to_path(&oversized_patch, &settings_str),
            Err(SettingsSaveError::SerializationFailed)
        );
        let after_ser_fail = load_settings_from_path(&settings_str, false, None);
        assert_eq!(after_ser_fail.theme, ThemePreference::Light);
        assert!(after_ser_fail.show_hidden_files);

        // Write failure (target path is a directory) returns WriteFailed!
        let blocked_dir = dir.path().join("blocked_dir");
        std::fs::create_dir(&blocked_dir).unwrap();
        let blocked_str = blocked_dir.to_string_lossy().into_owned();
        let small_patch = SettingsPatch {
            natural_sort: Some(false),
            ..Default::default()
        };
        assert_eq!(
            commit_settings_patch_to_path(&small_patch, &blocked_str),
            Err(SettingsSaveError::WriteFailed)
        );
    }

    #[test]
    fn commit_never_replaces_settings_it_could_not_read() {
        let dir = TempDir::new().unwrap();
        let settings_file = dir.path().join("settings.json");
        let path = settings_file.to_string_lossy().into_owned();
        let bak = dir.path().join("settings.json.bak");
        let patch = SettingsPatch {
            show_hidden_files: Some(true),
            ..Default::default()
        };
        let mut custom = default_settings();
        custom.preferred_terminal = "PowerShell".to_owned();

        // Another program holds the file: nothing may be written, even though the lock could be
        // gone by the time of the replacement.
        assert!(save_settings_to_path(&custom, &path));
        let before = std::fs::read(&settings_file).unwrap();
        {
            use std::os::windows::fs::OpenOptionsExt;
            let _locked = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_DELETE)
                .open(&settings_file)
                .unwrap();
            assert_eq!(
                commit_settings_patch_to_path(&patch, &path),
                Err(SettingsSaveError::ReadFailed)
            );
        }
        assert_eq!(std::fs::read(&settings_file).unwrap(), before);

        // Oversized: it cannot be copied aside, so it stays as it is.
        let oversized = vec![b' '; K_MAX_SETTINGS_BYTES + 1];
        std::fs::write(&settings_file, &oversized).unwrap();
        assert_eq!(
            commit_settings_patch_to_path(&patch, &path),
            Err(SettingsSaveError::ReadFailed)
        );
        assert_eq!(std::fs::read(&settings_file).unwrap(), oversized);
        assert!(!bak.exists());

        // Damaged: the user's text is kept as `.bak` before a valid file takes its place.
        let damaged = br#"{ "schemaVersion": 1, "tools": "#;
        std::fs::write(&settings_file, damaged).unwrap();
        let saved = commit_settings_patch_to_path(&patch, &path).unwrap();
        assert!(saved.show_hidden_files);
        assert_eq!(std::fs::read(&bak).unwrap(), damaged);

        // One damaged section: the others survive, and the original is kept as well.
        let partly =
            br#"{"schemaVersion": 1, "appearance": {"theme": "Dark"}, "search": {"retainSearchHistory": 7}}"#;
        std::fs::write(&settings_file, partly).unwrap();
        let saved = commit_settings_patch_to_path(&patch, &path).unwrap();
        assert_eq!(saved.theme, ThemePreference::Dark);
        assert_eq!(std::fs::read(&bak).unwrap(), partly);

        // No way to keep a copy: the damaged file is not replaced.
        std::fs::remove_file(&bak).unwrap();
        std::fs::create_dir(&bak).unwrap();
        std::fs::write(&settings_file, damaged).unwrap();
        assert_eq!(
            commit_settings_patch_to_path(&patch, &path),
            Err(SettingsSaveError::WriteFailed)
        );
        assert_eq!(std::fs::read(&settings_file).unwrap(), damaged);
    }

    #[test]
    fn settings_saved_with_a_byte_order_mark_are_read() {
        let dir = TempDir::new().unwrap();
        let settings_file = dir.path().join("settings.json");
        let mut bytes = b"\xEF\xBB\xBF".to_vec();
        bytes.extend_from_slice(br#"{"schemaVersion": 1, "appearance": {"theme": "Dark"}}"#);
        std::fs::write(&settings_file, bytes).unwrap();
        let loaded = load_settings_from_path(&settings_file.to_string_lossy(), false, None);
        assert_eq!(loaded.theme, ThemePreference::Dark);
    }

    /// A settings file with a mistake in it adds lines each time it is read, which is often.
    #[test]
    fn p6_settings_log_does_not_grow_for_ever() {
        let dir = TempDir::new().unwrap();
        let log = dir.path().join("settings.log");
        std::fs::write(&log, vec![b'x'; K_MAX_SETTINGS_LOG_BYTES as usize]).unwrap();
        log_fallback(Some(&log.to_string_lossy()), "message");
        assert_eq!(std::fs::read(&log).unwrap(), b"message\n");
        assert!(dir.path().join("settings.log.1").exists());
    }
}
