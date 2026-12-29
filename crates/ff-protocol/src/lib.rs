//! Wire protocol, shared-memory snapshot formats, settings, and diagnostics contracts.
//!
//! All binary wire, snapshot, and JSON parsers are 100% safe Rust; Win32 API calls
//! are confined exclusively to [`win32_io`].

pub mod commands;
pub mod diagnostics;
pub mod frame;
pub mod index_health;
pub mod records;
pub mod settings;
pub mod snapshot_format;
pub mod storage_snapshot;
pub mod ui_protocol;
pub mod user_profile;
pub mod version;
pub mod win32_io;
pub mod windows_path;
