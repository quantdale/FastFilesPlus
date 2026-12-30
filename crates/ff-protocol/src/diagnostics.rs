//! Append-only machine-readable diagnostics (`DiagnosticCode` 0..=47),
//! multi-process atomic `FILE_APPEND_DATA` logging, and redacted bundle export.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::win32_io::{
    append_atomic_log_line_with_rotation, current_process_id, current_thread_id, file_api_path,
    get_environment_variable,
};

const K_MAXIMUM_RECORD_BYTES: usize = 1024 * 1024;
const K_MAX_EXPORT_LOG_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum size of the active diagnostic log file before atomic rotation to `<log>.1`
/// (at most 1 backup retained => total on-disk footprint stays `<= 20 MiB`).
pub const K_MAX_DIAGNOSTIC_LOG_BYTES: u64 = 10 * 1024 * 1024;

static LOG_MUTEX: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DiagnosticCategory {
    #[default]
    IndexingError,
    InaccessibleDirectory,
    VolumeStateTransition,
    DatabaseError,
    UiInteraction,
    ProcessFailure,
}

impl DiagnosticCategory {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::IndexingError => "indexing-error",
            Self::InaccessibleDirectory => "inaccessible-directory",
            Self::VolumeStateTransition => "volume-state",
            Self::DatabaseError => "database-error",
            Self::UiInteraction => "ui-interaction",
            Self::ProcessFailure => "process-failure",
        }
    }
}

/// Stable append-only diagnostic codes (`0..=49`).
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DiagnosticCode {
    #[default]
    Unknown = 0,
    CorruptDb = 1,
    DatabaseOpenFailed = 2,
    WatchEvicted = 3,
    WatchEventCreateFailed = 4,
    WatchBufferOverflow = 5,
    WatchGaveUp = 6,
    WatchFailed = 7,
    SnapshotPublishFailed = 8,
    ForgetVolumeFailed = 9,
    EngineStatusChanged = 10,
    DirectoryAccessDenied = 11,
    DirectoryNotFound = 12,
    DirectoryEnumerationFailed = 13,
    EngineDirectoryRequestReceived = 14,
    EngineUiServerStartFailed = 15,
    EngineParkEventFailed = 16,
    EngineLaunched = 17,
    EnginePipeNotReady = 18,
    EngineLaunchFailed = 19,
    EngineNotFound = 20,
    EngineConnectFailed = 21,
    EngineConnectSucceeded = 22,
    EngineUnavailable = 23,
    EngineDisconnected = 24,
    UiDirectoryRequestQueued = 25,
    UiDirectoryRequestSent = 26,
    UiSnapshotPathMiss = 27,
    UiSnapshotColumnRefresh = 28,
    UiSnapshotReadFailed = 29,
    RawVolumeOpen = 30,
    CandidateMatrix = 31,
    StartupToken = 32,
    ProjectionMemoryPressure = 33,
    EngineSignatureRejected = 34,
    AuthenticodePinsUnconfigured = 35,
    SnapshotSubscribeInvalid = 36,
    WatchTerminalRefresh = 37,
    IndexedMergeSuppressed = 38,
    UiResultSuperseded = 39,
    UiCommandDispatched = 40,
    UiProviderChildQuery = 41,
    ScanFailed = 42,
    StaleScanTerminal = 43,
    ScanBatchApplyFailed = 44,
    ReconciliationDeferred = 45,
    DbIntegrityInconclusive = 46,
    UiShutdownPhase = 47,
    ProcessPanicked = 48,
    UiStartupFailed = 49,
}

#[must_use]
pub const fn diagnostic_code_name(code: DiagnosticCode) -> &'static str {
    match code {
        DiagnosticCode::Unknown => "FFDIAG_UNKNOWN",
        DiagnosticCode::CorruptDb => "FFDIAG_CORRUPT_DB",
        DiagnosticCode::DatabaseOpenFailed => "FFDIAG_DATABASE_OPEN_FAILED",
        DiagnosticCode::WatchEvicted => "FFDIAG_WATCH_EVICTED",
        DiagnosticCode::WatchEventCreateFailed => "FFDIAG_WATCH_EVENT_CREATE_FAILED",
        DiagnosticCode::WatchBufferOverflow => "FFDIAG_WATCH_BUFFER_OVERFLOW",
        DiagnosticCode::WatchGaveUp => "FFDIAG_WATCH_GAVE_UP",
        DiagnosticCode::WatchFailed => "FFDIAG_WATCH_FAILED",
        DiagnosticCode::SnapshotPublishFailed => "FFDIAG_SNAPSHOT_PUBLISH_FAILED",
        DiagnosticCode::ForgetVolumeFailed => "FFDIAG_FORGET_VOLUME_FAILED",
        DiagnosticCode::EngineStatusChanged => "FFDIAG_ENGINE_STATUS_CHANGED",
        DiagnosticCode::DirectoryAccessDenied => "FFDIAG_DIRECTORY_ACCESS_DENIED",
        DiagnosticCode::DirectoryNotFound => "FFDIAG_DIRECTORY_NOT_FOUND",
        DiagnosticCode::DirectoryEnumerationFailed => "FFDIAG_DIRECTORY_ENUMERATION_FAILED",
        DiagnosticCode::EngineDirectoryRequestReceived => {
            "FFDIAG_ENGINE_DIRECTORY_REQUEST_RECEIVED"
        }
        DiagnosticCode::EngineUiServerStartFailed => "FFDIAG_ENGINE_UI_SERVER_START_FAILED",
        DiagnosticCode::EngineParkEventFailed => "FFDIAG_ENGINE_PARK_EVENT_FAILED",
        DiagnosticCode::EngineLaunched => "FFDIAG_ENGINE_LAUNCHED",
        DiagnosticCode::EnginePipeNotReady => "FFDIAG_ENGINE_PIPE_NOT_READY",
        DiagnosticCode::EngineLaunchFailed => "FFDIAG_ENGINE_LAUNCH_FAILED",
        DiagnosticCode::EngineNotFound => "FFDIAG_ENGINE_NOT_FOUND",
        DiagnosticCode::EngineConnectFailed => "FFDIAG_ENGINE_CONNECT_FAILED",
        DiagnosticCode::EngineConnectSucceeded => "FFDIAG_ENGINE_CONNECT_SUCCEEDED",
        DiagnosticCode::EngineUnavailable => "FFDIAG_ENGINE_UNAVAILABLE",
        DiagnosticCode::EngineDisconnected => "FFDIAG_ENGINE_DISCONNECTED",
        DiagnosticCode::UiDirectoryRequestQueued => "FFDIAG_UI_DIRECTORY_REQUEST_QUEUED",
        DiagnosticCode::UiDirectoryRequestSent => "FFDIAG_UI_DIRECTORY_REQUEST_SENT",
        DiagnosticCode::UiSnapshotPathMiss => "FFDIAG_UI_SNAPSHOT_PATH_MISS",
        DiagnosticCode::UiSnapshotColumnRefresh => "FFDIAG_UI_SNAPSHOT_COLUMN_REFRESH",
        DiagnosticCode::UiSnapshotReadFailed => "FFDIAG_UI_SNAPSHOT_READ_FAILED",
        DiagnosticCode::RawVolumeOpen => "FFDIAG_RAW_VOLUME_OPEN",
        DiagnosticCode::CandidateMatrix => "FFDIAG_CANDIDATE_MATRIX",
        DiagnosticCode::StartupToken => "FFDIAG_STARTUP_TOKEN",
        DiagnosticCode::ProjectionMemoryPressure => "FFDIAG_PROJECTION_MEMORY_PRESSURE",
        DiagnosticCode::EngineSignatureRejected => "FFDIAG_ENGINE_SIGNATURE_REJECTED",
        DiagnosticCode::AuthenticodePinsUnconfigured => "FFDIAG_AUTHENTICODE_PINS_UNCONFIGURED",
        DiagnosticCode::SnapshotSubscribeInvalid => "FFDIAG_SNAPSHOT_SUBSCRIBE_INVALID",
        DiagnosticCode::WatchTerminalRefresh => "FFDIAG_WATCH_TERMINAL_REFRESH",
        DiagnosticCode::IndexedMergeSuppressed => "FFDIAG_INDEXED_MERGE_SUPPRESSED",
        DiagnosticCode::UiResultSuperseded => "FFDIAG_UI_RESULT_SUPERSEDED",
        DiagnosticCode::UiCommandDispatched => "FFDIAG_UI_COMMAND_DISPATCHED",
        DiagnosticCode::UiProviderChildQuery => "FFDIAG_UI_PROVIDER_CHILD_QUERY",
        DiagnosticCode::ScanFailed => "FFDIAG_SCAN_FAILED",
        DiagnosticCode::StaleScanTerminal => "FFDIAG_STALE_SCAN_TERMINAL",
        DiagnosticCode::ScanBatchApplyFailed => "FFDIAG_SCAN_BATCH_APPLY_FAILED",
        DiagnosticCode::ReconciliationDeferred => "FFDIAG_RECONCILIATION_DEFERRED",
        DiagnosticCode::DbIntegrityInconclusive => "FFDIAG_DB_INTEGRITY_INCONCLUSIVE",
        DiagnosticCode::UiShutdownPhase => "FFDIAG_UI_SHUTDOWN_PHASE",
        DiagnosticCode::ProcessPanicked => "FFDIAG_PROCESS_PANICKED",
        DiagnosticCode::UiStartupFailed => "FFDIAG_UI_STARTUP_FAILED",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiagnosticFormat {
    #[default]
    Text,
    Json,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiagnosticEvent {
    pub category: DiagnosticCategory,
    pub code: DiagnosticCode,
    pub path: String,
    pub volume_id: String,
    pub state: String,
    pub error_code: u32,
    pub item_count: u64,
    pub outcome: String,
    pub account_name: String,
    pub account_sid: String,
    pub privilege_held: bool,
    pub privilege_enabled: bool,
    pub candidate_id: String,
    pub privilege_name: String,
    pub group_context: String,
    pub journal_queried: bool,
    pub journal_query_error: u32,
    pub journal_read: bool,
    pub journal_read_error: u32,
    pub registration_order: u32,
    pub signature_thumbprint: String,
}

impl DiagnosticEvent {
    #[must_use]
    pub fn new(
        category: DiagnosticCategory,
        code: DiagnosticCode,
        path: impl Into<String>,
        volume_id: impl Into<String>,
        state: impl Into<String>,
        error_code: u32,
        item_count: u64,
    ) -> Self {
        Self {
            category,
            code,
            path: path.into(),
            volume_id: volume_id.into(),
            state: state.into(),
            error_code,
            item_count,
            ..Default::default()
        }
    }
}

/// Records every panic of this process, which otherwise leaves no trace in a windowed program.
///
/// Only the thread and the place in the source are kept. A panic message can quote file names.
pub fn record_panics() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = append_diagnostic(&panic_event(info.location()), DiagnosticFormat::Text);
        previous(info);
    }));
}

fn panic_event(location: Option<&std::panic::Location<'_>>) -> DiagnosticEvent {
    // The directories only describe the machine that built the program.
    let place = location.map_or_else(
        || "unknown".to_owned(),
        |at| {
            let file = at.file().rsplit(['\\', '/']).next().unwrap_or_default();
            format!("{file}:{}", at.line())
        },
    );
    let current = std::thread::current();
    let thread = current.name().unwrap_or("unnamed");
    DiagnosticEvent::new(
        DiagnosticCategory::ProcessFailure,
        DiagnosticCode::ProcessPanicked,
        "",
        "",
        format!("panicked-at={place},thread={thread}"),
        0,
        0,
    )
}

fn app_directory() -> Option<String> {
    if !crate::user_profile::is_enabled() {
        return None;
    }
    let base = get_environment_variable("LOCALAPPDATA")
        .or_else(|| get_environment_variable("PROGRAMDATA"))?;
    Some(format!("{base}\\FastFiles"))
}

#[must_use]
pub fn diagnostic_log_path() -> Option<String> {
    app_directory().map(|d| format!("{d}\\logs\\diagnostics.log"))
}

fn json_escape(value: &str) -> String {
    let mut result = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '"' => result.push_str("\\\""),
            '\\' => result.push_str("\\\\"),
            '\x08' => result.push_str("\\b"),
            '\x0c' => result.push_str("\\f"),
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(result, "\\u{:04x}", c as u32);
            }
            c => result.push(c),
        }
    }
    result
}

fn safe_field(value: &str) -> String {
    value
        .chars()
        .map(|c| match c {
            '\r' | '\n' | '\t' => ' ',
            other => other,
        })
        .collect()
}

#[must_use]
pub fn serialize_diagnostic_event(event: &DiagnosticEvent, format: DiagnosticFormat) -> String {
    use std::fmt::Write;

    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let now = dur.as_secs();
    let epoch_ms = dur.as_millis();
    let pid = current_process_id();
    let tid = current_thread_id();
    let message = if !event.state.is_empty() {
        event.state.as_str()
    } else if !event.outcome.is_empty() {
        event.outcome.as_str()
    } else {
        "diagnostic"
    };

    let mut output = String::new();
    if format == DiagnosticFormat::Json {
        let _ = write!(
            output,
            "{{\"timestamp\":{},\"category\":\"{}\",\"code\":{},\"codeName\":\"{}\",\"message\":\"{}\",\"path\":\"{}\",\"volume\":\"{}\",\"state\":\"{}\",\"outcome\":\"{}\",\"account\":\"{}\",\"sid\":\"{}\",\"privilegeHeld\":{},\"privilegeEnabled\":{},\"errorCode\":{},\"items\":{}",
            now,
            json_escape(event.category.as_str()),
            event.code as u32,
            diagnostic_code_name(event.code),
            json_escape(message),
            json_escape(&event.path),
            json_escape(&event.volume_id),
            json_escape(&event.state),
            json_escape(&event.outcome),
            json_escape(&event.account_name),
            json_escape(&event.account_sid),
            event.privilege_held,
            event.privilege_enabled,
            event.error_code,
            event.item_count,
        );
        if !event.candidate_id.is_empty() {
            let _ = write!(
                output,
                ",\"candidate\":\"{}\",\"privilegeName\":\"{}\",\"group\":\"{}\",\"journalQueried\":{},\"journalError\":{},\"journalRead\":{},\"journalReadError\":{},\"registrationOrder\":{}",
                json_escape(&event.candidate_id),
                json_escape(&event.privilege_name),
                json_escape(&event.group_context),
                event.journal_queried,
                event.journal_query_error,
                event.journal_read,
                event.journal_read_error,
                event.registration_order,
            );
        }
        if !event.signature_thumbprint.is_empty() {
            let _ = write!(
                output,
                ",\"signatureThumbprint\":\"{}\"",
                json_escape(&event.signature_thumbprint)
            );
        }
        let _ = write!(
            output,
            ",\"pid\":{pid},\"tid\":{tid},\"epochMs\":{epoch_ms}}}"
        );
        return output;
    }

    let _ = write!(
        output,
        "{} category={} code={} codeName={} path={} volume={} state={} message={} outcome={} account={} sid={} privilegeHeld={} privilegeEnabled={} error=0x{:x} items={}",
        now,
        event.category.as_str(),
        event.code as u32,
        diagnostic_code_name(event.code),
        safe_field(&event.path),
        safe_field(&event.volume_id),
        safe_field(&event.state),
        safe_field(message),
        safe_field(&event.outcome),
        safe_field(&event.account_name),
        safe_field(&event.account_sid),
        u8::from(event.privilege_held),
        u8::from(event.privilege_enabled),
        event.error_code,
        event.item_count,
    );
    if !event.candidate_id.is_empty() {
        let _ = write!(
            output,
            " candidate={} privilegeName={} group={} journalQueried={} journalError=0x{:x} journalRead={} journalReadError=0x{:x} regOrder={}",
            safe_field(&event.candidate_id),
            safe_field(&event.privilege_name),
            safe_field(&event.group_context),
            u8::from(event.journal_queried),
            event.journal_query_error,
            u8::from(event.journal_read),
            event.journal_read_error,
            event.registration_order,
        );
    }
    if !event.signature_thumbprint.is_empty() {
        let _ = write!(
            output,
            " signatureThumbprint={}",
            safe_field(&event.signature_thumbprint)
        );
    }
    let _ = write!(output, " pid={pid} tid={tid} epochMs={epoch_ms}");
    output
}

#[must_use]
pub fn append_diagnostic_to_path(
    path: &str,
    event: &DiagnosticEvent,
    format: DiagnosticFormat,
) -> bool {
    append_diagnostic_to_path_with_max_bytes(path, event, format, K_MAX_DIAGNOSTIC_LOG_BYTES)
}

/// Appends one diagnostic record atomically to `path`, rotating `path` to `<path>.1`
/// (overwriting any prior `.1` backup) whenever appending would exceed `max_bytes`.
#[must_use]
pub fn append_diagnostic_to_path_with_max_bytes(
    path: &str,
    event: &DiagnosticEvent,
    format: DiagnosticFormat,
    max_bytes: u64,
) -> bool {
    if let Some(parent) = Path::new(path).parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return false;
    }
    let mut record = serialize_diagnostic_event(event, format);
    record.push('\n');
    let bytes = record.as_bytes();
    if bytes.is_empty() || bytes.len() > K_MAXIMUM_RECORD_BYTES {
        return false;
    }
    let _guard = LOG_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    append_atomic_log_line_with_rotation(path, bytes, max_bytes)
}

#[must_use]
pub fn append_diagnostic(event: &DiagnosticEvent, format: DiagnosticFormat) -> bool {
    let Some(path) = diagnostic_log_path() else {
        return false;
    };
    append_diagnostic_to_path(&path, event, format)
}

/// FNV-1a hash over UTF-16LE bytes of a single path component (`%08x`).
#[must_use]
pub fn hash_path_component(component: &str) -> String {
    let mut hash: u32 = 2_166_136_261;
    for unit in component.encode_utf16() {
        let [low, high] = unit.to_le_bytes();
        hash ^= u32::from(low);
        hash = hash.wrapping_mul(16_777_619);
        hash ^= u32::from(high);
        hash = hash.wrapping_mul(16_777_619);
    }
    format!("{hash:08x}")
}

#[must_use]
pub fn redact_path(path: &str, include_literal_paths: bool) -> String {
    if include_literal_paths {
        return path.to_owned();
    }
    let mut parts = Vec::new();
    for segment in path.split(['\\', '/']) {
        if !segment.is_empty() {
            parts.push(hash_path_component(segment));
        }
    }
    parts.join("\\")
}

struct LogLine {
    category: String,
    path: String,
    volume: String,
    error_code: u32,
}

fn json_unescape(value: &str) -> Option<String> {
    let mut result = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            result.push(ch);
            continue;
        }
        let esc = chars.next()?;
        match esc {
            '"' => result.push('"'),
            '\\' => result.push('\\'),
            '/' => result.push('/'),
            'b' => result.push('\x08'),
            'f' => result.push('\x0c'),
            'n' => result.push('\n'),
            'r' => result.push('\r'),
            't' => result.push('\t'),
            'u' => {
                let mut hex = String::with_capacity(4);
                for _ in 0..4 {
                    hex.push(chars.next()?);
                }
                let code = u32::from_str_radix(&hex, 16).ok()?;
                result.push(char::from_u32(code)?);
            }
            _ => return None,
        }
    }
    Some(result)
}

fn extract_json_string(line: &str, name: &str) -> Option<(String, usize, usize)> {
    let marker = format!("\"{name}\":\"");
    let start = line.find(&marker)?;
    let encoded_start = start + marker.len();
    let bytes = line.as_bytes();
    let mut end = encoded_start;
    while end < bytes.len() {
        if bytes[end] == b'\\' {
            end += 2;
            continue;
        }
        if bytes[end] == b'"' {
            break;
        }
        end += 1;
    }
    if end >= bytes.len() {
        return None;
    }
    let decoded = json_unescape(&line[encoded_start..end])?;
    Some((decoded, encoded_start, end))
}

fn extract_json_u32(line: &str, name: &str) -> Option<u32> {
    let marker = format!("\"{name}\":");
    let start = line.find(&marker)?;
    let rest = &line[start + marker.len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u32>().ok()
}

fn parse_log_line(line: &str) -> Option<LogLine> {
    if line.starts_with('{') {
        let (category, _, _) = extract_json_string(line, "category")?;
        let path = extract_json_string(line, "path")
            .map(|(v, _, _)| v)
            .unwrap_or_default();
        let volume = extract_json_string(line, "volume")
            .map(|(v, _, _)| v)
            .unwrap_or_default();
        let error_code = extract_json_u32(line, "errorCode").unwrap_or(0);
        return Some(LogLine {
            category,
            path,
            volume,
            error_code,
        });
    }

    let field = |name: &str| -> String {
        let marker = format!("{name}=");
        let Some(start) = line.find(&marker) else {
            return String::new();
        };
        let value_start = start + marker.len();
        if value_start >= line.len() {
            return String::new();
        }
        let rest = &line[value_start..];
        let end = rest.find(' ').unwrap_or(rest.len());
        rest[..end].to_owned()
    };

    let path_range = || -> Option<(usize, usize)> {
        let marker_start = line
            .find(" path=")
            .map(|i| i + 1)
            .or_else(|| line.find("path="))?;
        let value_start = marker_start + 5;
        if value_start > line.len() {
            return None;
        }
        let mut value_end = line.rfind(" volume=").filter(|&i| i >= value_start);
        if value_end.is_none() {
            value_end = line.rfind(" state=").filter(|&i| i >= value_start);
        }
        Some((value_start, value_end.unwrap_or(line.len())))
    };

    let category = field("category");
    if category.is_empty() {
        return None;
    }
    let path = path_range()
        .map(|(s, e)| line[s..e].to_owned())
        .unwrap_or_default();
    let volume = field("volume");
    let error_text = field("error");
    let error_code = error_text
        .strip_prefix("0x")
        .or_else(|| error_text.strip_prefix("0X"))
        .and_then(|hex| u32::from_str_radix(hex, 16).ok())
        .unwrap_or(0);

    Some(LogLine {
        category,
        path,
        volume,
        error_code,
    })
}

/// The last whole lines of the log at `path`, at most `max_bytes` of them.
fn read_log_tail(path: &str, max_bytes: u64) -> Option<Vec<u8>> {
    let mut file = File::open(file_api_path(path)).ok()?;
    let total_bytes = file.seek(SeekFrom::End(0)).ok()?;
    let read_offset = total_bytes.saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(read_offset)).ok()?;
    let mut bytes = vec![0u8; (total_bytes - read_offset) as usize];
    file.read_exact(&mut bytes).ok()?;
    if read_offset > 0 {
        let first_line = bytes.iter().position(|&b| b == b'\n');
        bytes.drain(..first_line.map_or(bytes.len(), |end| end + 1));
    }
    Some(bytes)
}

#[must_use]
pub fn export_diagnostic_bundle_from_log(
    source_path: &str,
    destination_path: &str,
    include_literal_paths: bool,
) -> bool {
    use std::fmt::Write;

    if source_path.is_empty() || destination_path.is_empty() {
        return false;
    }
    let mut bytes = read_log_tail(source_path, K_MAX_EXPORT_LOG_BYTES).unwrap_or_default();
    // Right after a rotation nearly everything is in the older file.
    let room = K_MAX_EXPORT_LOG_BYTES.saturating_sub(bytes.len() as u64);
    if let Some(mut older) = read_log_tail(&format!("{source_path}.1"), room) {
        older.append(&mut bytes);
        bytes = older;
    }
    if bytes.is_empty() {
        return false;
    }

    let text = String::from_utf8_lossy(&bytes);

    let mut category_counts: BTreeMap<String, u32> = BTreeMap::new();
    let mut error_counts: BTreeMap<u32, u32> = BTreeMap::new();
    let mut depth_counts: BTreeMap<u32, u32> = BTreeMap::new();
    let mut volume_counts: BTreeMap<String, u32> = BTreeMap::new();
    let mut redacted_body = String::with_capacity(text.len());

    for raw_line in text.lines() {
        let mut line = raw_line.trim_end_matches('\r').to_owned();
        if line.is_empty() {
            continue;
        }
        if let Some(parsed) = parse_log_line(&line) {
            *category_counts.entry(parsed.category).or_insert(0) += 1;
            let vol_key = if parsed.volume.is_empty() {
                "(none)".to_owned()
            } else {
                parsed.volume
            };
            *volume_counts.entry(vol_key).or_insert(0) += 1;
            if parsed.error_code != 0 {
                *error_counts.entry(parsed.error_code).or_insert(0) += 1;
            }
            if !parsed.path.is_empty() {
                let depth = 1 + parsed
                    .path
                    .chars()
                    .filter(|&c| c == '\\' || c == '/')
                    .count();
                *depth_counts.entry(depth as u32).or_insert(0) += 1;

                if !include_literal_paths {
                    let redacted = redact_path(&parsed.path, false);
                    if line.starts_with('{') {
                        if let Some((_, vs, ve)) = extract_json_string(&line, "path") {
                            line.replace_range(vs..ve, &json_escape(&redacted));
                        }
                    } else if let Some(marker) = line
                        .find(" path=")
                        .map(|i| i + 1)
                        .or_else(|| line.find("path="))
                    {
                        let vs = marker + 5;
                        let ve = line
                            .rfind(" volume=")
                            .filter(|&i| i >= vs)
                            .or_else(|| line.rfind(" state=").filter(|&i| i >= vs))
                            .unwrap_or(line.len());
                        line.replace_range(vs..ve, &redacted);
                    }
                }
            }
        }
        redacted_body.push_str(&line);
        redacted_body.push('\n');
    }

    let mut bundle = String::new();
    let mode = if include_literal_paths {
        "literal paths (opt-in)"
    } else {
        "redacted (default)"
    };
    let _ = writeln!(bundle, "FastFiles diagnostic bundle");
    let _ = writeln!(bundle, "export mode: {mode}\n");
    let _ = writeln!(bundle, "== Per-category event counts ==");
    for (cat, count) in &category_counts {
        let _ = writeln!(bundle, "{cat}: {count}");
    }
    let _ = writeln!(bundle, "\n== Per-volume event counts ==");
    for (vol, count) in &volume_counts {
        let _ = writeln!(bundle, "{vol}: {count}");
    }
    let _ = writeln!(bundle, "\n== Error-code histogram ==");
    for (code, count) in &error_counts {
        let _ = writeln!(bundle, "0x{code:08x}: {count}");
    }
    let _ = writeln!(
        bundle,
        "\n== Directory-structure depth summary (errors per depth) =="
    );
    for (depth, count) in &depth_counts {
        let _ = writeln!(bundle, "depth {depth}: {count}");
    }
    let _ = writeln!(bundle, "\n== Redacted log body ==");
    bundle.push_str(&redacted_body);

    let Ok(mut out) = File::create(file_api_path(destination_path)) else {
        return false;
    };
    out.write_all(bundle.as_bytes()).is_ok() && out.flush().is_ok()
}

#[must_use]
pub fn export_diagnostic_bundle(destination_path: &str, include_literal_paths: bool) -> bool {
    let Some(source_path) = diagnostic_log_path() else {
        return false;
    };
    export_diagnostic_bundle_from_log(&source_path, destination_path, include_literal_paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn code_names_and_fnv1a_path_hashing() {
        assert_eq!(
            diagnostic_code_name(DiagnosticCode::Unknown),
            "FFDIAG_UNKNOWN"
        );
        assert_eq!(
            diagnostic_code_name(DiagnosticCode::AuthenticodePinsUnconfigured),
            "FFDIAG_AUTHENTICODE_PINS_UNCONFIGURED"
        );
        assert_eq!(
            diagnostic_code_name(DiagnosticCode::UiShutdownPhase),
            "FFDIAG_UI_SHUTDOWN_PHASE"
        );

        let hashed = redact_path(r"C:\Users\Alice\SecretProject", false);
        assert!(!hashed.contains("Alice"));
        assert!(!hashed.contains("SecretProject"));
        assert_eq!(hashed.split('\\').count(), 4);
        assert_eq!(hash_path_component("Alice").len(), 8);
    }

    #[test]
    fn panic_events_name_the_place_but_no_directories() {
        let here = std::panic::Location::caller();
        let line = here.line();
        let event = std::thread::Builder::new()
            .name("ff-worker".to_owned())
            .spawn(move || panic_event(Some(here)))
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(event.code, DiagnosticCode::ProcessPanicked);
        assert_eq!(
            event.state,
            format!("panicked-at=diagnostics.rs:{line},thread=ff-worker")
        );
        assert!(event.path.is_empty());
        assert!(panic_event(None).state.starts_with("panicked-at=unknown,"));
    }

    #[test]
    fn atomic_append_and_redacted_bundle_export() {
        let dir = TempDir::new().unwrap();
        let log_path = dir.path().join("diagnostics.log");
        let bundle_redacted = dir.path().join("bundle_redacted.txt");
        let bundle_literal = dir.path().join("bundle_literal.txt");

        let ev1 = DiagnosticEvent::new(
            DiagnosticCategory::InaccessibleDirectory,
            DiagnosticCode::DirectoryAccessDenied,
            r"C:\Users\Alice\Private Folder\file.txt",
            "C:",
            "access-denied",
            5,
            0,
        );
        let ev2 = DiagnosticEvent::new(
            DiagnosticCategory::DatabaseError,
            DiagnosticCode::AuthenticodePinsUnconfigured,
            r"D:\Secret\db.sqlite",
            "D:",
            "pins-unconfigured",
            0x8007_0005,
            1,
        );

        let log_str = log_path.to_string_lossy().into_owned();
        assert!(append_diagnostic_to_path(
            &log_str,
            &ev1,
            DiagnosticFormat::Text
        ));
        assert!(append_diagnostic_to_path(
            &log_str,
            &ev2,
            DiagnosticFormat::Json
        ));

        assert!(export_diagnostic_bundle_from_log(
            &log_str,
            &bundle_redacted.to_string_lossy(),
            false
        ));
        let redacted_text = std::fs::read_to_string(&bundle_redacted).unwrap();
        assert!(!redacted_text.contains("Alice"));
        assert!(!redacted_text.contains("Private Folder"));
        assert!(!redacted_text.contains("Secret"));
        assert!(redacted_text.contains("inaccessible-directory: 1"));
        assert!(redacted_text.contains("database-error: 1"));
        assert!(redacted_text.contains("0x00000005: 1"));
        assert!(redacted_text.contains("0x80070005: 1"));

        assert!(export_diagnostic_bundle_from_log(
            &log_str,
            &bundle_literal.to_string_lossy(),
            true
        ));
        let literal_text = std::fs::read_to_string(&bundle_literal).unwrap();
        assert!(literal_text.contains(r"C:\Users\Alice\Private Folder\file.txt"));
        assert!(literal_text.contains(r"D:\\Secret\\db.sqlite"));
    }

    #[test]
    fn log_rotation_caps_size_overwrites_single_backup_and_handles_concurrency() {
        let dir = TempDir::new().unwrap();
        let log_path = dir.path().join("diagnostics.log");
        let backup_path = dir.path().join("diagnostics.log.1");
        let log_str = log_path.to_string_lossy().into_owned();
        let max_bytes: u64 = 1024;

        // Phase 1: Write enough records to trigger multiple rotations; verify single `.1` backup
        // gets overwritten and total footprint stays <= 2 * max_bytes.
        for i in 0..40u32 {
            let ev = DiagnosticEvent::new(
                DiagnosticCategory::UiInteraction,
                DiagnosticCode::EngineConnectSucceeded,
                format!(r"C:\Test\Path_{i:04}"),
                "C:",
                format!("gen-{i:04}"),
                0,
                u64::from(i),
            );
            assert!(append_diagnostic_to_path_with_max_bytes(
                &log_str,
                &ev,
                DiagnosticFormat::Text,
                max_bytes,
            ));
        }

        assert!(log_path.exists(), "active log must exist after rotation");
        assert!(
            backup_path.exists(),
            "single .1 backup must exist after rotation"
        );
        assert!(
            !dir.path().join("diagnostics.log.2").exists(),
            "at most 1 backup file may be retained"
        );
        let active_len = std::fs::metadata(&log_path).unwrap().len();
        let backup_len = std::fs::metadata(&backup_path).unwrap().len();
        assert!(
            active_len <= max_bytes,
            "active log {active_len} exceeded cap {max_bytes}"
        );
        assert!(
            backup_len <= max_bytes,
            "backup log {backup_len} exceeded cap {max_bytes}"
        );
        // Latest record must be present in active log; earliest record must have been rotated out.
        let active_text = std::fs::read_to_string(&log_path).unwrap();
        let backup_text = std::fs::read_to_string(&backup_path).unwrap();
        assert!(active_text.contains("gen-0039"));
        assert!(
            !active_text.contains("gen-0000") && !backup_text.contains("gen-0000"),
            "oldest rotated backup must be overwritten on subsequent rotations"
        );

        // Phase 2: Multi-threaded concurrent appends under tight rotation threshold.
        let conc_path = dir.path().join("concurrent.log");
        let conc_backup = dir.path().join("concurrent.log.1");
        let conc_str = conc_path.to_string_lossy().into_owned();
        std::thread::scope(|scope| {
            for worker in 0..4u32 {
                let p = conc_str.clone();
                scope.spawn(move || {
                    for seq in 0..25u32 {
                        let ev = DiagnosticEvent::new(
                            DiagnosticCategory::VolumeStateTransition,
                            DiagnosticCode::EngineStatusChanged,
                            format!(r"C:\Worker{worker}\Item{seq}"),
                            "C:",
                            "concurrent-rotation",
                            0,
                            u64::from(seq),
                        );
                        assert!(append_diagnostic_to_path_with_max_bytes(
                            &p,
                            &ev,
                            DiagnosticFormat::Text,
                            2048,
                        ));
                    }
                });
            }
        });

        let c_active = std::fs::metadata(&conc_path).unwrap().len();
        let c_backup = std::fs::metadata(&conc_backup).unwrap().len();
        assert!(c_active <= 2048, "concurrent active log {c_active} > 2048");
        assert!(c_backup <= 2048, "concurrent backup log {c_backup} > 2048");
        for line in std::fs::read_to_string(&conc_path).unwrap().lines() {
            assert!(
                line.contains("FFDIAG_ENGINE_STATUS_CHANGED"),
                "corrupted/torn line detected after concurrent rotation: {line}"
            );
        }
    }

    #[test]
    fn p6_export_includes_the_rotated_log() {
        let dir = TempDir::new().unwrap();
        let log = dir.path().join("diagnostics.log");
        let bundle = dir.path().join("bundle.txt");
        let (log, bundle) = (log.to_string_lossy(), bundle.to_string_lossy());
        let export = || {
            assert!(export_diagnostic_bundle_from_log(&log, &bundle, true));
            std::fs::read_to_string(&*bundle).unwrap()
        };
        std::fs::write(format!("{log}.1"), "older\n").unwrap();
        assert!(export().contains("older\n"));
        std::fs::write(&*log, "newer\n").unwrap();
        assert!(export().contains("older\nnewer\n"));

        std::fs::write(&*log, "cut off here\nkept\n").unwrap();
        assert_eq!(read_log_tail(&log, 8).unwrap(), b"kept\n");
    }
}
