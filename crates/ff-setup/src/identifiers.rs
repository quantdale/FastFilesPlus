//! Shared service, group, pipe, snapshot, task, and executable identifiers.
//!
//! Centralized here so `FastFilesIndexSvc`, `FastFilesEngine`, `FastFiles`,
//! and `FastFilesSetup` cannot disagree on any Win32 object or executable name.

/// SCM service name for the privileged index service.
pub const SERVICE_NAME: &str = "FastFilesIndexSvc";

/// SCM display name for the privileged index service.
pub const SERVICE_DISPLAY_NAME: &str = "FastFiles Index Service";

/// Virtual service account name retained for non-production/dev registration.
pub const SERVICE_VIRTUAL_ACCOUNT_NAME: &str = r"NT SERVICE\FastFilesIndexSvc";

/// Local group created at install time whose members may reach the privileged pipe.
pub const AUTHORIZED_CLIENT_GROUP_NAME: &str = "FastFilesUsers";

/// Privileged IPC pipe (`FastFilesEngine` <-> `FastFilesIndexSvc`).
pub const CTRL_PIPE_NAME: &str = r"\\.\pipe\FastFiles.Svc.Ctrl";

/// Format prefix for the same-privilege UI control pipe (`FastFiles` <-> `FastFilesEngine`).
pub const UI_CTRL_PIPE_NAME_PREFIX: &str = r"\\.\pipe\FastFiles.Ui.Ctrl";

/// Returns the per-session UI control pipe name (`\\.\pipe\FastFiles.Ui.Ctrl.<SessionId>`).
pub fn ui_ctrl_pipe_name(session_id: u32) -> String {
    format!(r"{UI_CTRL_PIPE_NAME_PREFIX}.{session_id}")
}

/// Session-local prefix for the read-only snapshot shared-memory section.
pub const SNAPSHOT_SECTION_NAME_PREFIX: &str = r"Local\FastFiles.IndexSnapshot";

/// Returns the session-scoped snapshot section base prefix (`Local\FastFiles.IndexSnapshot.<SessionId>`).
pub fn snapshot_section_name_for_session(session_id: u32) -> String {
    format!(r"{SNAPSHOT_SECTION_NAME_PREFIX}.{session_id}")
}

/// Root-relative Task Scheduler folder path for the engine logon task.
pub const ENGINE_TASK_FOLDER: &str = r"\FastFiles\";

/// Scheduled Task name for `FastFilesEngine`.
pub const ENGINE_TASK_NAME: &str = "FastFilesEngine";

/// Executable file names installed under `%ProgramFiles%\FastFiles`.
pub const UI_EXE_NAME: &str = "FastFiles.exe";
pub const ENGINE_EXE_NAME: &str = "FastFilesEngine.exe";
pub const INDEX_SVC_EXE_NAME: &str = "FastFilesIndexSvc.exe";
pub const SETUP_EXE_NAME: &str = "FastFilesSetup.exe";
