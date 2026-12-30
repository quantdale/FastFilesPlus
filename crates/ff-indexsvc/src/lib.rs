//! Privileged stateless NTFS MFT/USN relay service (`FastFilesIndexSvc`).

mod file_records;
mod win32_util;

pub mod client_authentication;
pub mod command_surface;
pub mod connection_registry;
pub mod diagnostics_hardening;
pub mod dll_hardening;
pub mod journal_worker_boundary;
pub mod privilege_verification;
pub mod scan_attempt_barrier;
pub mod scan_worker_boundary;
pub mod service_connection;
pub mod service_worker_lifecycle;
pub mod staleness_monitor;
pub mod usn_journal_reader;
pub mod volume_enumeration;
pub mod volume_scanner;
pub mod write_deadline;
