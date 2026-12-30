//! Unprivileged per-session FastFiles index engine, snapshot publisher, and UI server.

mod compact_exclusions;
mod compact_overlay;
mod win32_util;

pub mod abandoned_scratch;
pub mod background_crawler;
pub mod compact_search;
pub mod degraded_enumerator;
pub mod directory_watcher;
pub mod idle_manager;
pub mod index_pipeline;
pub mod privileged_connection;
pub mod snapshot_publisher;
pub mod teardown_deadline;
pub mod ui_server;
pub mod volume_identity;
pub mod volume_session_manager;
