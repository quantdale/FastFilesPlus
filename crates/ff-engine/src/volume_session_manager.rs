//! Single-owner privileged volume lifecycle manager (`Start` / `Resume` /
//! `Reconcile` per volume, USN journal streaming, retry ownership, and periodic
//! reconciliation).
//!
//! Eliminates the C++ dual-lock hazard by consolidating all session, volume,
//! retry, pause, and lifecycle fields under a single `Mutex<ManagerState>`.
//! Pipe request serialization uses a dedicated `request_mutex` that is never
//! acquired while holding `state`, and `state` is never held across outbound
//! `PrivilegedConnection::send_request` calls or external callbacks.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ff_indexstore::identity::{VolumeKey, VolumeRowId};
use ff_protocol::commands::{
    CloseUsnJournalRequest, K_MAX_SCAN_CURSOR_LENGTH_BYTES, K_START_VOLUME_SCAN_LOW_PRIORITY,
    MessageType, OpenUsnJournalRequest, StartVolumeScanRequest, StopVolumeScanRequest, VolumeId,
    VolumeInfo,
};
use ff_protocol::diagnostics::{
    DiagnosticCategory, DiagnosticCode, DiagnosticEvent, DiagnosticFormat, append_diagnostic,
};
use ff_protocol::records::{
    MftRecordV1, MftRecordV2, UsnDeltaV2, UsnDeltaV3, upgrade_usn_delta_v1,
};
use ff_protocol::settings::{VolumeSetting, load_settings};
use ff_protocol::ui_protocol::{
    ForgetUnavailableVolumeStatus, UnavailableVolumeRecord, VolumeStatusFlags, VolumeStatusRecord,
};
use ff_protocol::version::{
    K_CURRENT_PROTOCOL_VERSION, ProtocolVersion, supports_scan_attempt_started,
};
use parking_lot::{Condvar, Mutex};
use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;

use crate::index_pipeline::{IndexPipeline, ReconciliationPassOutcome, scan_rules_text};
use crate::privileged_connection::{ConnectionState, PrivilegedConnection, UnavailableReason};
use crate::volume_identity::{
    resolve_drive_letter_for_volume_key, resolve_volume_key_for_drive_letter,
};

const K_BATCH_PUBLISH_INTERVAL: Duration = Duration::from_millis(1500);
/// Gives a drive that was just plugged in time to become readable.
const K_RELIST_DELAY: Duration = Duration::from_secs(2);
const K_SCHEDULER_INTERVAL: Duration = Duration::from_secs(10 * 60);
const K_FAILED_SCAN_RETRY_INTERVAL: Duration = Duration::from_secs(5);
const K_RECONCILIATION_INTERVAL_SECS: u64 = 6 * 60 * 60;
/// The least time between the scans that folder moves ask for. A program that keeps moving folders
/// out of an excluded place would otherwise keep the drive busy.
const K_REQUESTED_RECONCILIATION_INTERVAL_SECS: u64 = 5 * 60;
const K_MAX_FAILED_SCAN_RETRIES: u32 = 3;
const K_SCAN_CURSOR_CAPACITY: usize = K_MAX_SCAN_CURSOR_LENGTH_BYTES as usize;

pub type SnapshotPublishCallback = Arc<dyn Fn() + Send + Sync>;
pub type VolumeStatusChangeCallback = Arc<dyn Fn(&[VolumeStatusRecord]) + Send + Sync>;
pub type MaintenanceCallback = Arc<dyn Fn(&IndexPipeline) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetryPhase {
    None,
    Immediate,
    Scheduler,
    AwaitingIdleDrop,
}

#[derive(Debug, Clone)]
struct RetryState {
    phase: RetryPhase,
    attempt_count: u32,
    next_retry_at: Option<Instant>,
}

impl Default for RetryState {
    fn default() -> Self {
        Self {
            phase: RetryPhase::None,
            attempt_count: 0,
            next_retry_at: None,
        }
    }
}

#[derive(Debug, Clone)]
struct VolumeSession {
    ephemeral_id: VolumeId,
    volume_row_id: VolumeRowId,
    drive_letter: u16,
    scan_complete: bool,
    scan_cursor: Vec<u8>,
    journal_id: u64,
    last_usn: u64,
    advertised_tail_usn: u64,
    pending_journal_baseline: Option<(u64, u64)>,
    last_reconciliation_time: u64,
    /// The regular reconciliation is to run now, because the index lacks something.
    reconcile_now: bool,
    scan_active: bool,
    attempt_id: u64,
    awaiting_attempt_start: bool,
    scan_batch_failed: bool,
    reconciling: bool,
    /// The index pass this session began. A pass of the crawler on the same volume is not ours to
    /// finish: it has seen other files, and finishing it would remove the rest.
    reconcile_pass_id: u64,
    reconcile_failed: bool,
    /// The rules have changed since the last full scan began, which left files out by the old ones.
    rules_changed: bool,
    /// The rules that `reconcile_pass_id` began with.
    pass_rules: String,
    /// Mirrors the durable marker: only a full reconciliation may complete this volume.
    recovery_pending: bool,
    journal_opening: bool,
    journal_active: bool,
    journal_generation: u64,
    batch_count: u64,
    total_records_received: u64,
    setting: VolumeSetting,
    retry: RetryState,
    journal_retry: RetryState,
}

impl VolumeSession {
    fn requested_reconciliation_is_due(&self, now_unix: u64) -> bool {
        self.reconcile_now
            && now_unix.saturating_sub(self.last_reconciliation_time)
                >= K_REQUESTED_RECONCILIATION_INTERVAL_SECS
    }

    fn begin_reconciliation_pass(&mut self, pipeline: &IndexPipeline) {
        self.reconcile_pass_id = pipeline.begin_crawl_reconciliation_pass(self.volume_row_id);
        self.rules_changed = false;
        // This scan is as good as the one that was asked for.
        self.reconcile_now = false;
        let _ = pipeline.take_rescan_request(self.volume_row_id);
        self.pass_rules = scan_rules_text(&self.setting);
    }

    /// After a complete scan: asks for another one if the rules changed meanwhile.
    fn rescan_for_changed_rules(&mut self) -> bool {
        let needed = std::mem::take(&mut self.rules_changed);
        if needed {
            self.reconcile_failed = true;
            self.retry = RetryState {
                phase: RetryPhase::Immediate,
                attempt_count: 0,
                next_retry_at: Some(Instant::now()),
            };
        }
        needed
    }
}

#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionJournalSnapshot {
    pub journal_opening: bool,
    pub journal_active: bool,
    pub journal_id: u64,
    pub last_usn: u64,
    pub advertised_tail_usn: u64,
    pub scan_complete: bool,
    pub scan_active: bool,
    pub reconciling: bool,
    pub reconcile_failed: bool,
    pub retry_attempts: u32,
    pub journal_retry_attempts: u32,
}

#[derive(Debug, Clone)]
enum OutboundCommand {
    EnumerateVolumes,
    StartScan {
        ephemeral_id: VolumeId,
        flags: u16,
        cursor: Vec<u8>,
        protocol: ProtocolVersion,
    },
    StopScan {
        ephemeral_id: VolumeId,
    },
    OpenJournal {
        ephemeral_id: VolumeId,
        resume_usn: u64,
    },
    CloseJournal {
        ephemeral_id: VolumeId,
    },
    ResetScanAuthority,
}

struct ManagerState {
    running: bool,
    connection_state: ConnectionState,
    unavailable_reason: UnavailableReason,
    negotiated_version: ProtocolVersion,
    globally_paused: bool,
    paused_drives: HashSet<u16>,
    sessions_by_ephemeral: HashMap<u32, VolumeSession>,
    ephemeral_by_row: HashMap<i64, VolumeId>,
    observed_letters: HashSet<u16>,
    scan_attempt_seq: u64,
    last_snapshot_publish: Instant,
    last_scheduler_tick: Instant,
    settings_cache: Vec<VolumeSetting>,
    last_emitted_statuses: Vec<VolumeStatusRecord>,
    idle_drop_pending: bool,
    /// Whether the service has named its volumes since it was connected.
    volume_list_received: bool,
    /// Drive letters present when the service was last asked for its volumes.
    listed_drive_mask: u32,
    /// When to ask again because drives came or went.
    relist_due: Option<Instant>,
    retry_interval: Duration,
}

impl ManagerState {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            running: false,
            connection_state: ConnectionState::Disconnected,
            unavailable_reason: UnavailableReason::None,
            negotiated_version: K_CURRENT_PROTOCOL_VERSION,
            globally_paused: false,
            paused_drives: HashSet::new(),
            sessions_by_ephemeral: HashMap::new(),
            ephemeral_by_row: HashMap::new(),
            observed_letters: HashSet::new(),
            scan_attempt_seq: 0,
            last_snapshot_publish: now,
            last_scheduler_tick: now,
            settings_cache: Vec::new(),
            last_emitted_statuses: Vec::new(),
            idle_drop_pending: false,
            volume_list_received: false,
            listed_drive_mask: 0,
            relist_due: None,
            retry_interval: K_FAILED_SCAN_RETRY_INTERVAL,
        }
    }

    /// Whether the service must be asked for its volumes again, given the letters now in use.
    fn is_relist_due(&mut self, drive_mask: u32, now: Instant) -> bool {
        if drive_mask != self.listed_drive_mask {
            self.listed_drive_mask = drive_mask;
            self.relist_due = Some(now + K_RELIST_DELAY);
        }
        self.relist_due.take_if(|due| *due <= now).is_some()
    }

    fn is_drive_paused(&self, drive_letter: u16) -> bool {
        let upper = ascii_upper_u16(drive_letter);
        self.globally_paused || self.paused_drives.contains(&upper)
    }

    fn build_volume_statuses(&self) -> Vec<VolumeStatusRecord> {
        let mut by_drive: HashMap<u8, VolumeStatusRecord> = HashMap::new();

        for session in self.sessions_by_ephemeral.values() {
            if session.drive_letter == 0 || session.drive_letter > u16::from(u8::MAX) {
                continue;
            }
            let drive_u16 = ascii_upper_u16(session.drive_letter);
            let drive_u8 = drive_u16 as u8;
            let mut flags = VolumeStatusFlags::empty();
            if self.connection_state == ConnectionState::Active {
                flags |= VolumeStatusFlags::REACHABLE;
            }
            if session.scan_active {
                flags |= VolumeStatusFlags::SCANNING;
            }
            if session.reconciling
                || session.reconcile_failed
                || session.journal_retry.phase != RetryPhase::None
            {
                flags |= VolumeStatusFlags::NEEDS_RECONCILIATION;
            }
            if !session.scan_complete
                || session.retry.phase != RetryPhase::None
                || session.journal_retry.phase != RetryPhase::None
            {
                flags |= VolumeStatusFlags::PARTIALLY_INDEXED;
            }
            if self.is_drive_paused(drive_u16) {
                flags |= VolumeStatusFlags::PAUSED;
            }
            if session.awaiting_attempt_start {
                flags |= VolumeStatusFlags::PENDING_DECISION;
            }
            by_drive.insert(
                drive_u8,
                VolumeStatusRecord {
                    drive_letter: drive_u8,
                    flags: flags.bits(),
                },
            );
        }

        for &drive in &self.observed_letters {
            let upper = ascii_upper_u16(drive);
            if upper == 0 || upper > u16::from(u8::MAX) {
                continue;
            }
            let drive_u8 = upper as u8;
            by_drive.entry(drive_u8).or_insert_with(|| {
                let mut flags = VolumeStatusFlags::PARTIALLY_INDEXED;
                if self.is_drive_paused(upper) {
                    flags |= VolumeStatusFlags::PAUSED;
                }
                VolumeStatusRecord {
                    drive_letter: drive_u8,
                    flags: flags.bits(),
                }
            });
        }

        let mut list: Vec<VolumeStatusRecord> = by_drive.into_values().collect();
        list.sort_by_key(|r| r.drive_letter);
        list
    }
}

#[derive(Default)]
struct Callbacks {
    on_snapshot_publish: Option<SnapshotPublishCallback>,
    on_volume_status_change: Option<VolumeStatusChangeCallback>,
    on_maintenance: Option<MaintenanceCallback>,
}

/// Coordinates privileged volume scanning, USN streaming, retry scheduling,
/// and reconciliation over `PrivilegedConnection` + `IndexPipeline`.
pub struct VolumeSessionManager {
    connection: Arc<PrivilegedConnection>,
    pipeline: Arc<IndexPipeline>,
    state: Mutex<ManagerState>,
    wake_cv: Condvar,
    request_mutex: Mutex<()>,
    /// Held while the scan state is read and passed on, so that an older answer never comes last.
    bulk_scan_flag_mutex: Mutex<()>,
    #[cfg(test)]
    sent_commands: Mutex<Vec<OutboundCommand>>,
    callbacks: Mutex<Callbacks>,
    scheduler_thread: Mutex<Option<JoinHandle<()>>>,
    stopping: AtomicBool,
}

impl VolumeSessionManager {
    #[must_use]
    pub fn new(connection: Arc<PrivilegedConnection>, pipeline: Arc<IndexPipeline>) -> Self {
        Self {
            connection,
            pipeline,
            state: Mutex::new(ManagerState::new()),
            wake_cv: Condvar::new(),
            request_mutex: Mutex::new(()),
            bulk_scan_flag_mutex: Mutex::new(()),
            #[cfg(test)]
            sent_commands: Mutex::new(Vec::new()),
            callbacks: Mutex::new(Callbacks::default()),
            scheduler_thread: Mutex::new(None),
            stopping: AtomicBool::new(false),
        }
    }

    pub fn set_snapshot_publish_callback(&self, cb: Option<SnapshotPublishCallback>) {
        self.callbacks.lock().on_snapshot_publish = cb;
    }

    pub fn set_volume_status_change_callback(&self, cb: Option<VolumeStatusChangeCallback>) {
        self.callbacks.lock().on_volume_status_change = cb;
    }

    pub fn set_maintenance_callback(&self, cb: Option<MaintenanceCallback>) {
        self.callbacks.lock().on_maintenance = cb;
    }

    pub fn start(self: &Arc<Self>, install_dir: std::path::PathBuf) {
        {
            let mut guard = self.state.lock();
            if guard.running {
                return;
            }
            guard.running = true;
            let loaded = load_settings(false);
            guard.settings_cache = loaded.indexing;
            guard.last_scheduler_tick = Instant::now();
            guard.last_snapshot_publish = Instant::now();
        }
        self.stopping.store(false, Ordering::Release);
        self.install_connection_callbacks();

        let mgr_weak = Arc::downgrade(self);
        self.connection.start(
            install_dir,
            Arc::new(move |conn_state, reason| {
                if let Some(mgr) = mgr_weak.upgrade() {
                    mgr.on_connection_state_change(conn_state, reason);
                }
            }),
        );

        let mgr_sched = Arc::clone(self);
        let handle = thread::Builder::new()
            .name("ff-volume-scheduler".to_owned())
            .spawn(move || mgr_sched.scheduler_loop())
            .ok();
        *self.scheduler_thread.lock() = handle;
    }

    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
        {
            let mut guard = self.state.lock();
            if !guard.running {
                return;
            }
            guard.running = false;
            guard.sessions_by_ephemeral.clear();
            guard.ephemeral_by_row.clear();
            self.wake_cv.notify_all();
        }

        self.connection.stop();

        if let Some(handle) = self.scheduler_thread.lock().take() {
            let _ = handle.join();
        }
        self.pipeline.set_bulk_scan_active(false);
    }

    /// Refreshes settings from disk and reconciles active scan/watch rules.
    pub fn reload_settings(&self) {
        let loaded = load_settings(false);
        let settings_list = loaded.indexing;
        let mut commands = Vec::new();
        let mut any_rule_changed = false;
        {
            let mut guard = self.state.lock();
            guard.settings_cache = settings_list.clone();
            let protocol = guard.negotiated_version;
            let active = guard.connection_state == ConnectionState::Active;
            let globally_paused = guard.globally_paused;
            let paused_drives = guard.paused_drives.clone();
            let mut attempt_seq = guard.scan_attempt_seq;

            for session in guard.sessions_by_ephemeral.values_mut() {
                let new_setting = find_setting_for_drive(&settings_list, session.drive_letter);
                let changed = new_setting != session.setting;
                if changed {
                    any_rule_changed = true;
                }
                // Stays set until a scan begins from the start, however long that has to wait.
                session.rules_changed |= new_setting.rules != session.setting.rules;
                session.setting = new_setting;
                self.pipeline
                    .set_volume_rules(session.volume_row_id, session.setting.clone());

                if !session.setting.enabled {
                    if session.scan_active {
                        commands.push(OutboundCommand::StopScan {
                            ephemeral_id: session.ephemeral_id,
                        });
                        if !supports_scan_attempt_started(protocol) {
                            commands.push(OutboundCommand::ResetScanAuthority);
                        }
                        session.scan_active = false;
                        session.awaiting_attempt_start = false;
                    }
                    if session.journal_active || session.journal_opening {
                        commands.push(OutboundCommand::CloseJournal {
                            ephemeral_id: session.ephemeral_id,
                        });
                        session.journal_active = false;
                        session.journal_opening = false;
                        session.journal_generation = session.journal_generation.wrapping_add(1);
                    }
                    session.journal_retry = RetryState::default();
                } else if changed
                    && !session.scan_active
                    && active
                    && !globally_paused
                    && !paused_drives.contains(&ascii_upper_u16(session.drive_letter))
                {
                    if session.scan_complete && !session.reconciling {
                        if session.journal_active || session.journal_opening {
                            commands.push(OutboundCommand::CloseJournal {
                                ephemeral_id: session.ephemeral_id,
                            });
                            session.journal_active = false;
                            session.journal_opening = false;
                            session.journal_generation = session.journal_generation.wrapping_add(1);
                        }
                        session.pending_journal_baseline = None;
                        session.reconciling = true;
                        session.reconcile_failed = false;
                        session.scan_active = true;
                        session.scan_batch_failed = false;
                        session.awaiting_attempt_start = supports_scan_attempt_started(protocol);
                        session.batch_count = 0;
                        session.total_records_received = 0;
                        attempt_seq = attempt_seq.wrapping_add(1);
                        session.attempt_id = attempt_seq;
                        session.begin_reconciliation_pass(&self.pipeline);
                        commands.push(OutboundCommand::StartScan {
                            ephemeral_id: session.ephemeral_id,
                            flags: K_START_VOLUME_SCAN_LOW_PRIORITY,
                            cursor: Vec::new(),
                            protocol,
                        });
                    } else {
                        enqueue_session_activation(
                            &self.pipeline,
                            session,
                            protocol,
                            &mut attempt_seq,
                            &mut commands,
                        );
                    }
                }
            }
            guard.scan_attempt_seq = attempt_seq;
        }
        self.update_bulk_scan_flag();
        self.execute_commands(&commands);
        if any_rule_changed {
            self.publish_snapshot();
        }
        self.emit_status_if_changed();
    }

    pub fn set_paused(&self, paused: bool) {
        let mut commands = Vec::new();
        {
            let mut guard = self.state.lock();
            if guard.globally_paused == paused && (paused || guard.paused_drives.is_empty()) {
                return;
            }
            guard.globally_paused = paused;
            if !paused {
                guard.paused_drives.clear();
            }
            let protocol = guard.negotiated_version;
            let paused_drives = guard.paused_drives.clone();
            let active = guard.connection_state == ConnectionState::Active;
            let mut attempt_seq = guard.scan_attempt_seq;

            if paused {
                let mut stopped_legacy_scan = false;
                for session in guard.sessions_by_ephemeral.values_mut() {
                    if session.scan_active {
                        commands.push(OutboundCommand::StopScan {
                            ephemeral_id: session.ephemeral_id,
                        });
                        if !supports_scan_attempt_started(protocol) {
                            stopped_legacy_scan = true;
                        }
                        session.scan_active = false;
                        session.awaiting_attempt_start = false;
                    }
                    if session.journal_active || session.journal_opening {
                        commands.push(OutboundCommand::CloseJournal {
                            ephemeral_id: session.ephemeral_id,
                        });
                        session.journal_active = false;
                        session.journal_opening = false;
                        session.journal_generation = session.journal_generation.wrapping_add(1);
                    }
                }
                if stopped_legacy_scan {
                    commands.push(OutboundCommand::ResetScanAuthority);
                }
            } else if active {
                for session in guard.sessions_by_ephemeral.values_mut() {
                    if !paused_drives.contains(&ascii_upper_u16(session.drive_letter)) {
                        session.journal_retry = RetryState::default();
                        enqueue_session_activation(
                            &self.pipeline,
                            session,
                            protocol,
                            &mut attempt_seq,
                            &mut commands,
                        );
                    }
                }
            }
            guard.scan_attempt_seq = attempt_seq;
        }
        self.update_bulk_scan_flag();
        self.execute_commands(&commands);
        self.emit_status_if_changed();
    }

    pub fn set_volume_paused(&self, drive_letter: u16, paused: bool) {
        let upper = ascii_upper_u16(drive_letter);
        if !(b'A' as u16..=b'Z' as u16).contains(&upper) {
            return;
        }
        let mut commands = Vec::new();
        {
            let mut guard = self.state.lock();
            if paused {
                guard.paused_drives.insert(upper);
            } else {
                guard.paused_drives.remove(&upper);
            }
            let globally_paused = guard.globally_paused;
            let active = guard.connection_state == ConnectionState::Active;
            let protocol = guard.negotiated_version;
            let mut attempt_seq = guard.scan_attempt_seq;

            for session in guard.sessions_by_ephemeral.values_mut() {
                if ascii_upper_u16(session.drive_letter) != upper {
                    continue;
                }
                if paused || globally_paused {
                    if session.scan_active {
                        commands.push(OutboundCommand::StopScan {
                            ephemeral_id: session.ephemeral_id,
                        });
                        if !supports_scan_attempt_started(protocol) {
                            commands.push(OutboundCommand::ResetScanAuthority);
                        }
                        session.scan_active = false;
                        session.awaiting_attempt_start = false;
                    }
                    if session.journal_active || session.journal_opening {
                        commands.push(OutboundCommand::CloseJournal {
                            ephemeral_id: session.ephemeral_id,
                        });
                        session.journal_active = false;
                        session.journal_opening = false;
                        session.journal_generation = session.journal_generation.wrapping_add(1);
                    }
                } else if active {
                    session.journal_retry = RetryState::default();
                    enqueue_session_activation(
                        &self.pipeline,
                        session,
                        protocol,
                        &mut attempt_seq,
                        &mut commands,
                    );
                }
            }
            guard.scan_attempt_seq = attempt_seq;
        }
        self.update_bulk_scan_flag();
        self.execute_commands(&commands);
        self.emit_status_if_changed();
    }

    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.state.lock().globally_paused
    }

    #[must_use]
    pub fn is_privileged_active(&self) -> bool {
        self.state.lock().connection_state == ConnectionState::Active
    }

    /// Whether the service indexes `drive_letter`, so that the crawler must leave it alone. Until
    /// the service has named its volumes, that is taken to be true of every drive.
    #[must_use]
    pub fn serves_drive(&self, drive_letter: u16) -> bool {
        let state = self.state.lock();
        state.connection_state == ConnectionState::Active
            && (!state.volume_list_received
                || state.sessions_by_ephemeral.values().any(|session| {
                    drive_letter != 0 && session.drive_letter == ascii_upper_u16(drive_letter)
                }))
    }

    /// The volumes the service indexes, with their drive letters.
    #[must_use]
    pub fn served_volumes(&self) -> Vec<(u16, VolumeRowId)> {
        let state = self.state.lock();
        let sessions = state.sessions_by_ephemeral.values();
        sessions
            .map(|session| (session.drive_letter, session.volume_row_id))
            .collect()
    }

    /// Whether the change journal keeps this volume's index current. Otherwise its rows are only
    /// as fresh as the last scan or crawl.
    #[must_use]
    pub fn is_index_current(&self, volume_row_id: VolumeRowId) -> bool {
        let state = self.state.lock();
        state.connection_state == ConnectionState::Active
            && state.sessions_by_ephemeral.values().any(|session| {
                session.volume_row_id == volume_row_id
                    && session.scan_complete
                    && session.journal_active
                    && !session.reconciling
            })
    }

    #[must_use]
    pub fn has_active_scan(&self) -> bool {
        self.state
            .lock()
            .sessions_by_ephemeral
            .values()
            .any(|s| s.scan_active)
    }

    pub fn observe_drive_letter(&self, drive_letter: u16) {
        let upper = ascii_upper_u16(drive_letter);
        if !(b'A' as u16..=b'Z' as u16).contains(&upper) {
            return;
        }
        let inserted = self.state.lock().observed_letters.insert(upper);
        if inserted {
            self.emit_status_if_changed();
        }
    }

    /// Drops drive letters that are no longer in use from the reported statuses.
    pub fn forget_absent_drive_letters(&self, drive_mask: u32) {
        self.state.lock().observed_letters.retain(|&letter| {
            letter
                .checked_sub(u16::from(b'A'))
                .and_then(|bit| drive_mask.checked_shr(u32::from(bit)))
                .is_some_and(|rest| rest & 1 != 0)
        });
        self.emit_status_if_changed();
    }

    #[must_use]
    pub fn get_volume_statuses(&self) -> Vec<VolumeStatusRecord> {
        self.state.lock().build_volume_statuses()
    }

    pub fn on_user_activity(&self) {
        self.pipeline.notify_user_activity();
        let mut should_reconnect = false;
        {
            let mut guard = self.state.lock();
            guard.idle_drop_pending = false;
            if guard.running
                && guard.unavailable_reason == UnavailableReason::IdleDropped
                && guard.connection_state == ConnectionState::Disconnected
            {
                should_reconnect = true;
            }
        }
        if should_reconnect {
            self.connection.request_reconnect();
        }
    }

    /// Initiates a privileged scan-based reconciliation pass for `drive_letter`
    /// (or all active non-paused volumes when `drive_letter == 0`).
    pub fn request_reconciliation(&self, drive_letter: u16) -> bool {
        let upper = ascii_upper_u16(drive_letter);
        let mut commands = Vec::new();
        let mut started_any = false;

        {
            let mut guard = self.state.lock();
            if guard.connection_state != ConnectionState::Active || guard.globally_paused {
                return false;
            }
            let protocol = guard.negotiated_version;
            let paused_drives = guard.paused_drives.clone();
            let mut attempt_seq = guard.scan_attempt_seq;

            for session in guard.sessions_by_ephemeral.values_mut() {
                if upper != 0 && ascii_upper_u16(session.drive_letter) != upper {
                    continue;
                }
                if paused_drives.contains(&ascii_upper_u16(session.drive_letter))
                    || !session.setting.enabled
                    || session.reconciling
                    || session.scan_active
                {
                    continue;
                }
                if session.journal_active || session.journal_opening {
                    commands.push(OutboundCommand::CloseJournal {
                        ephemeral_id: session.ephemeral_id,
                    });
                    session.journal_active = false;
                    session.journal_opening = false;
                    session.journal_generation = session.journal_generation.wrapping_add(1);
                }
                session.pending_journal_baseline = None;
                session.reconciling = true;
                session.reconcile_failed = false;
                session.scan_active = true;
                session.scan_batch_failed = false;
                session.awaiting_attempt_start = supports_scan_attempt_started(protocol);
                session.batch_count = 0;
                session.total_records_received = 0;
                attempt_seq = attempt_seq.wrapping_add(1);
                session.attempt_id = attempt_seq;
                let ephemeral_id = session.ephemeral_id;

                session.begin_reconciliation_pass(&self.pipeline);
                commands.push(OutboundCommand::StartScan {
                    ephemeral_id,
                    flags: K_START_VOLUME_SCAN_LOW_PRIORITY,
                    cursor: Vec::new(),
                    protocol,
                });
                started_any = true;
            }
            guard.scan_attempt_seq = attempt_seq;
        }

        if started_any {
            self.update_bulk_scan_flag();
            self.execute_commands(&commands);
            self.emit_status_if_changed();
        }
        started_any
    }

    #[must_use]
    pub fn get_unavailable_volumes(&self) -> Vec<UnavailableVolumeRecord> {
        let active_rows: HashSet<VolumeRowId> = {
            let guard = self.state.lock();
            guard
                .sessions_by_ephemeral
                .values()
                .map(|s| s.volume_row_id)
                .collect()
        };

        self.pipeline
            .get_all_volumes()
            .into_iter()
            // Without the service no volume has a session, but the mounted ones are available.
            .filter(|v| !v.available && !active_rows.contains(&v.row_id) && v.entry_count > 0)
            .map(|v| UnavailableVolumeRecord {
                volume_row_id: v.row_id.0,
                volume_guid: v.key.volume_guid,
                serial_number: v.key.serial_number,
                entry_count: v.entry_count,
            })
            .collect()
    }

    pub fn forget_unavailable_volume(&self, volume_row_id: i64) -> ForgetUnavailableVolumeStatus {
        let row_id = VolumeRowId(volume_row_id);
        let is_active = {
            let guard = self.state.lock();
            guard.ephemeral_by_row.contains_key(&volume_row_id)
        };
        if is_active {
            return ForgetUnavailableVolumeStatus::VolumeAvailable;
        }
        let Some(volume) = self.pipeline.get_volume_metadata(row_id) else {
            return ForgetUnavailableVolumeStatus::NotFound;
        };
        if volume.available {
            return ForgetUnavailableVolumeStatus::VolumeAvailable;
        }
        if self.pipeline.forget_volume(row_id) {
            self.publish_snapshot();
            ForgetUnavailableVolumeStatus::Removed
        } else {
            ForgetUnavailableVolumeStatus::Failed
        }
    }

    fn install_connection_callbacks(self: &Arc<Self>) {
        let w = Arc::downgrade(self);
        self.connection
            .set_volume_list_callback(Arc::new(move |volumes| {
                if let Some(m) = w.upgrade() {
                    m.on_volume_list(volumes);
                }
            }));

        let w = Arc::downgrade(self);
        self.connection
            .set_scan_attempt_started_callback(Arc::new(move |vol_id| {
                if let Some(m) = w.upgrade() {
                    m.on_scan_attempt_started(vol_id);
                }
            }));

        let w = Arc::downgrade(self);
        self.connection
            .set_scan_batch_callback(Arc::new(move |vol_id, cursor, records| {
                if let Some(m) = w.upgrade() {
                    m.on_scan_batch(vol_id, cursor, records);
                }
            }));

        let w = Arc::downgrade(self);
        self.connection
            .set_scan_batch_v2_callback(Arc::new(move |vol_id, cursor, records| {
                if let Some(m) = w.upgrade() {
                    m.on_scan_batch_v2(vol_id, cursor, records);
                }
            }));

        let w = Arc::downgrade(self);
        self.connection
            .set_scan_complete_callback(Arc::new(move |vol_id| {
                if let Some(m) = w.upgrade() {
                    m.on_scan_complete(vol_id);
                }
            }));

        let w = Arc::downgrade(self);
        self.connection
            .set_scan_failed_callback(Arc::new(move |vol_id| {
                if let Some(m) = w.upgrade() {
                    m.on_scan_failed(vol_id);
                }
            }));

        let w = Arc::downgrade(self);
        self.connection.set_journal_opened_callback(Arc::new(
            move |vol_id, journal_id, first_usn| {
                if let Some(m) = w.upgrade() {
                    m.on_journal_opened(vol_id, journal_id, first_usn);
                }
            },
        ));

        let w = Arc::downgrade(self);
        self.connection
            .set_journal_batch_callback(Arc::new(move |vol_id, next_usn, records| {
                if let Some(m) = w.upgrade() {
                    m.on_journal_batch(vol_id, next_usn, records);
                }
            }));

        let w = Arc::downgrade(self);
        self.connection.set_journal_batch_v3_callback(Arc::new(
            move |vol_id, next_usn, records| {
                if let Some(m) = w.upgrade() {
                    m.on_journal_batch_v3(vol_id, next_usn, records);
                }
            },
        ));

        let w = Arc::downgrade(self);
        self.connection
            .set_journal_resume_invalid_callback(Arc::new(move |vol_id| {
                if let Some(m) = w.upgrade() {
                    m.on_journal_resume_invalid(vol_id);
                }
            }));
    }

    fn on_connection_state_change(&self, conn_state: ConnectionState, reason: UnavailableReason) {
        let mut enumerate_needed = false;
        let mut aborted_reconciliations = Vec::new();
        let mut should_wake = false;
        let mut ended_sessions = Vec::new();

        {
            let mut guard = self.state.lock();
            guard.connection_state = conn_state;
            guard.unavailable_reason = reason;

            if conn_state == ConnectionState::Active {
                guard.negotiated_version = self.connection.negotiated_version();
                guard.idle_drop_pending = false;
                guard.volume_list_received = false;
                guard.listed_drive_mask = current_drive_mask();
                guard.relist_due = None;
                enumerate_needed = true;
                should_wake = true;
            } else if conn_state == ConnectionState::Disconnected {
                for session in guard.sessions_by_ephemeral.values_mut() {
                    session.scan_active = false;
                    session.awaiting_attempt_start = false;
                    session.journal_active = false;
                    session.journal_opening = false;
                    session.journal_generation = session.journal_generation.wrapping_add(1);
                    session.pending_journal_baseline = None;
                    if session.reconciling {
                        session.reconciling = false;
                        aborted_reconciliations
                            .push((session.volume_row_id, session.reconcile_pass_id));
                    }
                    ended_sessions.push((session.volume_row_id, session.drive_letter));
                }
                guard.sessions_by_ephemeral.clear();
                guard.ephemeral_by_row.clear();
            }
        }

        for (row_id, pass_id) in aborted_reconciliations {
            self.pipeline
                .abort_crawl_reconciliation_pass(row_id, pass_id);
        }
        // Losing the service does not take the drives away: their rows stay in search, and the
        // crawler carries on. Only a drive that is really gone is hidden.
        for (row_id, drive_letter) in ended_sessions {
            let present = self.pipeline.get_volume_metadata(row_id).is_some_and(|m| {
                resolve_volume_key_for_drive_letter(drive_letter).as_ref() == Some(&m.key)
            });
            if !present {
                let _ = self
                    .pipeline
                    .set_volume_available(row_id, false, current_unix_secs());
            }
        }
        self.update_bulk_scan_flag();

        if enumerate_needed {
            self.execute_commands(&[OutboundCommand::EnumerateVolumes]);
        }
        if should_wake {
            self.wake_cv.notify_all();
        }
        self.emit_status_if_changed();
    }

    fn on_volume_list(&self, volumes: Vec<VolumeInfo>) {
        self.on_volume_list_with_resolver(volumes, &|vol| {
            if vol.drive_letter == 0 {
                None
            } else {
                resolve_volume_key_for_drive_letter(vol.drive_letter)
            }
        });
    }

    fn on_volume_list_with_resolver(
        &self,
        volumes: Vec<VolumeInfo>,
        resolver: &dyn Fn(&VolumeInfo) -> Option<VolumeKey>,
    ) {
        let mut commands = Vec::new();
        let mut previously_active_rows = Vec::new();
        let now_ts = current_unix_secs();

        {
            let mut guard = self.state.lock();
            if !guard.running || guard.connection_state != ConnectionState::Active {
                return;
            }

            let protocol = guard.negotiated_version;
            let loaded_settings = load_settings(false).indexing;
            guard.settings_cache = loaded_settings.clone();
            let globally_paused = guard.globally_paused;
            let paused_drives = guard.paused_drives.clone();
            let mut attempt_seq = guard.scan_attempt_seq;

            for old in guard.sessions_by_ephemeral.values() {
                previously_active_rows.push(old.volume_row_id);
            }
            let mut previous = std::mem::take(&mut guard.sessions_by_ephemeral);
            guard.ephemeral_by_row.clear();
            guard.volume_list_received = true;

            for vol in volumes {
                let Some(key) = resolver(&vol) else {
                    continue;
                };
                let row_id = self.pipeline.resolve_volume(&key);
                if row_id.0 <= 0 {
                    continue;
                }
                let meta = self.pipeline.get_volume_metadata(row_id);
                let drive_letter = ascii_upper_u16(if vol.drive_letter != 0 {
                    vol.drive_letter
                } else {
                    resolve_drive_letter_for_volume_key(&key).unwrap_or(0)
                });
                if drive_letter != 0 {
                    guard.observed_letters.insert(drive_letter);
                }

                // The list was asked for again because another drive came or went. What runs on
                // this one goes on.
                if previous.get(&vol.id.0).is_some_and(|session| {
                    session.volume_row_id == row_id && session.drive_letter == drive_letter
                }) && let Some(session) = previous.remove(&vol.id.0)
                {
                    guard.ephemeral_by_row.insert(row_id.0, vol.id);
                    guard.sessions_by_ephemeral.insert(vol.id.0, session);
                    continue;
                }

                let _ = self.pipeline.set_volume_available(row_id, true, now_ts);

                let setting = find_setting_for_drive(&loaded_settings, drive_letter);
                self.pipeline.set_volume_rules(row_id, setting.clone());
                // An edit made without a session, or one that a disconnect or an exit cut short.
                let rules = scan_rules_text(&setting);
                let rules_changed = match self.pipeline.scanned_rules(row_id) {
                    Some(scanned) => scanned != rules,
                    None => {
                        let _ = self.pipeline.set_scanned_rules(row_id, &rules);
                        false
                    }
                };

                let mut session = VolumeSession {
                    ephemeral_id: vol.id,
                    volume_row_id: row_id,
                    drive_letter,
                    scan_complete: meta.as_ref().is_some_and(|m| m.scan_complete),
                    scan_cursor: meta
                        .as_ref()
                        .map_or_else(Vec::new, |m| m.scan_cursor.clone()),
                    journal_id: meta.as_ref().and_then(|m| m.journal_id).unwrap_or(0),
                    last_usn: meta.as_ref().map_or(0, |m| m.resume_usn),
                    advertised_tail_usn: 0,
                    pending_journal_baseline: None,
                    reconcile_now: false,
                    last_reconciliation_time: meta
                        .as_ref()
                        .map_or(0, |m| m.last_reconciliation_time),
                    scan_active: false,
                    attempt_id: 0,
                    awaiting_attempt_start: false,
                    scan_batch_failed: false,
                    reconciling: false,
                    reconcile_pass_id: 0,
                    reconcile_failed: false,
                    rules_changed,
                    pass_rules: String::new(),
                    recovery_pending: meta.as_ref().is_some_and(|m| m.recovery_pending),
                    journal_opening: false,
                    journal_active: false,
                    journal_generation: 0,
                    batch_count: 0,
                    total_records_received: 0,
                    setting,
                    retry: RetryState::default(),
                    journal_retry: RetryState::default(),
                };

                let paused =
                    globally_paused || paused_drives.contains(&ascii_upper_u16(drive_letter));
                if !paused && session.setting.enabled {
                    enqueue_session_activation(
                        &self.pipeline,
                        &mut session,
                        protocol,
                        &mut attempt_seq,
                        &mut commands,
                    );
                }

                guard.ephemeral_by_row.insert(row_id.0, vol.id);
                guard.sessions_by_ephemeral.insert(vol.id.0, session);
            }
            guard.scan_attempt_seq = attempt_seq;

            for ended in previous.values().filter(|session| session.reconciling) {
                self.pipeline
                    .abort_crawl_reconciliation_pass(ended.volume_row_id, ended.reconcile_pass_id);
            }
            let current_rows: HashSet<i64> = guard.ephemeral_by_row.keys().copied().collect();
            for old_row in previously_active_rows {
                if !current_rows.contains(&old_row.0) {
                    let _ = self.pipeline.set_volume_available(old_row, false, now_ts);
                }
            }
        }

        self.update_bulk_scan_flag();
        self.execute_commands(&commands);
        self.emit_status_if_changed();
    }

    fn on_scan_attempt_started(&self, ephemeral_id: VolumeId) {
        let mut woke = false;
        {
            let mut guard = self.state.lock();
            if let Some(session) = guard.sessions_by_ephemeral.get_mut(&ephemeral_id.0)
                && session.awaiting_attempt_start
            {
                session.awaiting_attempt_start = false;
                woke = true;
            }
        }
        if woke {
            self.wake_cv.notify_all();
        }
    }

    fn on_scan_batch(&self, ephemeral_id: VolumeId, cursor: Vec<u8>, records: Vec<MftRecordV1>) {
        self.handle_decoded_scan_batch(ephemeral_id, cursor, records.len(), |row_id| {
            self.pipeline.apply_mft_batch(row_id, &records)
        });
    }

    fn on_scan_batch_v2(&self, ephemeral_id: VolumeId, cursor: Vec<u8>, records: Vec<MftRecordV2>) {
        self.handle_decoded_scan_batch(ephemeral_id, cursor, records.len(), |row_id| {
            self.pipeline.apply_mft_batch_v2(row_id, &records)
        });
    }

    fn handle_decoded_scan_batch(
        &self,
        ephemeral_id: VolumeId,
        cursor: Vec<u8>,
        record_count: usize,
        apply_fn: impl FnOnce(VolumeRowId) -> bool,
    ) {
        let (row_id, attempt_id, reconciling) = {
            let mut guard = self.state.lock();
            let Some(session) = guard.sessions_by_ephemeral.get_mut(&ephemeral_id.0) else {
                return;
            };
            // Ordering barrier + contiguous-prefix guard: discard stale frames and drain any
            // subsequent batches in an attempt once an earlier batch or checkpoint failed so
            // neither cursor ever advances past an uncommitted gap.
            if session.awaiting_attempt_start || !session.scan_active || session.scan_batch_failed {
                return;
            }
            session.batch_count += 1;
            session.total_records_received += record_count as u64;
            (
                session.volume_row_id,
                session.attempt_id,
                session.reconciling,
            )
        };

        if !apply_fn(row_id) {
            let mut guard = self.state.lock();
            if let Some(session) = guard.sessions_by_ephemeral.get_mut(&ephemeral_id.0)
                && session.attempt_id == attempt_id
                && session.scan_active
            {
                session.scan_batch_failed = true;
            }
            return;
        }

        // Seen evidence lives in memory, so a reconciliation can only restart from the beginning and
        // must not leave a cursor behind.
        let cursor = if reconciling { Vec::new() } else { cursor };
        if !cursor.is_empty() && !self.pipeline.set_scan_cursor(row_id, &cursor) {
            let mut guard = self.state.lock();
            if let Some(session) = guard.sessions_by_ephemeral.get_mut(&ephemeral_id.0)
                && session.attempt_id == attempt_id
                && session.scan_active
            {
                session.scan_batch_failed = true;
            }
            return;
        }

        let publish_now = {
            let mut guard = self.state.lock();
            if let Some(session) = guard.sessions_by_ephemeral.get_mut(&ephemeral_id.0)
                && session.attempt_id == attempt_id
                && session.scan_active
                && !session.scan_batch_failed
                && !cursor.is_empty()
            {
                session.scan_cursor = cursor;
            }
            let now = Instant::now();
            if now.duration_since(guard.last_snapshot_publish) >= K_BATCH_PUBLISH_INTERVAL {
                guard.last_snapshot_publish = now;
                true
            } else {
                false
            }
        };

        if publish_now {
            self.publish_snapshot();
        }
    }

    fn on_scan_complete(&self, ephemeral_id: VolumeId) {
        let (row_id, attempt_id, batch_failed, reconciling, pass_id, pending_baseline, pass_rules) = {
            let mut guard = self.state.lock();
            let Some(session) = guard.sessions_by_ephemeral.get_mut(&ephemeral_id.0) else {
                return;
            };
            if session.awaiting_attempt_start || !session.scan_active {
                return;
            }
            session.scan_active = false;
            let failed = session.scan_batch_failed;
            session.scan_batch_failed = false;
            let rec = session.reconciling;
            let baseline = session.pending_journal_baseline;
            (
                session.volume_row_id,
                session.attempt_id,
                failed,
                rec,
                session.reconcile_pass_id,
                baseline,
                session.pass_rules.clone(),
            )
        };

        let mut commands = Vec::new();

        if batch_failed {
            if reconciling {
                self.pipeline
                    .abort_crawl_reconciliation_pass(row_id, pass_id);
                let _ = append_diagnostic(
                    &DiagnosticEvent {
                        category: DiagnosticCategory::IndexingError,
                        code: DiagnosticCode::ScanBatchApplyFailed,
                        volume_id: ephemeral_id.0.to_string(),
                        ..Default::default()
                    },
                    DiagnosticFormat::Text,
                );
            }
            let mut guard = self.state.lock();
            let retry_interval = guard.retry_interval;
            if let Some(session) = guard.sessions_by_ephemeral.get_mut(&ephemeral_id.0)
                && session.attempt_id == attempt_id
            {
                if reconciling {
                    session.reconciling = false;
                    session.reconcile_failed = true;
                } else {
                    session.scan_complete = false;
                }
                schedule_retry_locked(session, retry_interval);
            }
            guard.last_snapshot_publish = Instant::now();
        } else if reconciling {
            let outcome = self
                .pipeline
                .finish_crawl_reconciliation_pass(row_id, pass_id);
            let now_secs = current_unix_secs();
            let durable_ok = outcome == ReconciliationPassOutcome::Completed
                && self.pipeline.complete_reconciliation_metadata(
                    row_id,
                    now_secs,
                    pending_baseline,
                );
            if durable_ok {
                let _ = self.pipeline.set_scanned_rules(row_id, &pass_rules);
            }

            let mut guard = self.state.lock();
            let paused = guard.globally_paused;
            let paused_drives = guard.paused_drives.clone();
            let retry_interval = guard.retry_interval;
            if let Some(session) = guard.sessions_by_ephemeral.get_mut(&ephemeral_id.0)
                && session.attempt_id == attempt_id
            {
                session.reconciling = false;
                if durable_ok {
                    session.reconcile_failed = false;
                    session.recovery_pending = false;
                    session.scan_complete = true;
                    session.scan_cursor.clear();
                    session.retry = RetryState::default();
                    session.last_reconciliation_time = now_secs;
                    if let Some((jid, usn)) = session.pending_journal_baseline.take() {
                        session.journal_id = jid;
                        session.last_usn = usn;
                    }
                    if !session.rescan_for_changed_rules()
                        && !paused
                        && !paused_drives.contains(&ascii_upper_u16(session.drive_letter))
                        && session.setting.enabled
                        && !session.journal_active
                        && !session.journal_opening
                    {
                        enqueue_journal_open_locked(session, &mut commands);
                    }
                } else {
                    session.reconcile_failed = true;
                    session.scan_complete = false;
                    schedule_retry_locked(session, retry_interval);
                }
            }
            guard.last_snapshot_publish = Instant::now();
        } else {
            let marked_ok = self.pipeline.mark_scan_complete(row_id);
            let mut guard = self.state.lock();
            let paused = guard.globally_paused;
            let paused_drives = guard.paused_drives.clone();
            let retry_interval = guard.retry_interval;
            if let Some(session) = guard.sessions_by_ephemeral.get_mut(&ephemeral_id.0)
                && session.attempt_id == attempt_id
            {
                if marked_ok {
                    session.scan_complete = true;
                    session.scan_cursor.clear();
                    session.retry = RetryState::default();
                    if !session.rescan_for_changed_rules()
                        && !paused
                        && !paused_drives.contains(&ascii_upper_u16(session.drive_letter))
                        && session.setting.enabled
                        && !session.journal_active
                        && !session.journal_opening
                    {
                        enqueue_journal_open_locked(session, &mut commands);
                    }
                } else {
                    session.scan_complete = false;
                    session.reconcile_failed |= session.recovery_pending;
                    schedule_retry_locked(session, retry_interval);
                }
            }
            guard.last_snapshot_publish = Instant::now();
        }

        self.update_bulk_scan_flag();
        self.publish_snapshot();
        self.execute_commands(&commands);
        self.wake_cv.notify_all();
        self.emit_status_if_changed();
    }

    fn on_scan_failed(&self, ephemeral_id: VolumeId) {
        let mut aborted_reconcile_row = None;

        {
            let mut guard = self.state.lock();
            let retry_interval = guard.retry_interval;
            let Some(session) = guard.sessions_by_ephemeral.get_mut(&ephemeral_id.0) else {
                return;
            };
            if session.awaiting_attempt_start || !session.scan_active {
                return;
            }
            session.scan_active = false;
            session.scan_batch_failed = false;
            if session.reconciling {
                session.reconciling = false;
                session.reconcile_failed = true;
                aborted_reconcile_row = Some((session.volume_row_id, session.reconcile_pass_id));
                schedule_retry_locked(session, retry_interval);
            } else {
                schedule_retry_locked(session, retry_interval);
            }
        }

        if let Some((row_id, pass_id)) = aborted_reconcile_row {
            self.pipeline
                .abort_crawl_reconciliation_pass(row_id, pass_id);
        }

        let _ = append_diagnostic(
            &DiagnosticEvent {
                category: DiagnosticCategory::IndexingError,
                code: DiagnosticCode::ScanFailed,
                volume_id: ephemeral_id.0.to_string(),
                ..Default::default()
            },
            DiagnosticFormat::Text,
        );

        self.update_bulk_scan_flag();
        self.wake_cv.notify_all();
        self.emit_status_if_changed();
    }

    fn on_journal_opened(&self, ephemeral_id: VolumeId, journal_id: u64, advertised_tail_usn: u64) {
        enum OpenAction {
            Ignore {
                close_stray: bool,
            },
            Mismatch {
                row_id: VolumeRowId,
            },
            FirstOpen {
                row_id: VolumeRowId,
                journal_gen: u64,
                committed_usn: u64,
            },
            Matched,
        }

        let action = {
            let mut guard = self.state.lock();
            let connected = guard.running && guard.connection_state == ConnectionState::Active;
            let globally_paused = guard.globally_paused;
            let paused_drives = guard.paused_drives.clone();
            let Some(session) = guard.sessions_by_ephemeral.get_mut(&ephemeral_id.0) else {
                return;
            };
            let drive_paused =
                globally_paused || paused_drives.contains(&ascii_upper_u16(session.drive_letter));
            if !connected
                || drive_paused
                || !session.setting.enabled
                || !session.scan_complete
                || session.scan_active
                || session.reconciling
                || !session.journal_opening
            {
                // After a quick pause and resume, the answer to the first request can have been
                // taken for the answer to the second. The stream is then the one in use.
                let in_use = session.journal_active && session.journal_id == journal_id;
                OpenAction::Ignore {
                    close_stray: connected && !in_use,
                }
            } else {
                session.journal_opening = false;
                session.advertised_tail_usn = advertised_tail_usn;
                if session.journal_id != 0 && session.journal_id != journal_id {
                    // Journal ID changed while offline: fence stream and invalidate durably
                    // before trusting the new journal baseline.
                    session.journal_active = false;
                    session.journal_generation = session.journal_generation.wrapping_add(1);
                    session.scan_complete = false;
                    session.scan_cursor.clear();
                    session.journal_id = 0;
                    session.last_usn = 0;
                    session.pending_journal_baseline = None;
                    OpenAction::Mismatch {
                        row_id: session.volume_row_id,
                    }
                } else if session.journal_id == 0 {
                    // First identification: keep the committed resume point separate from
                    // `advertised_tail_usn` so a disconnect before backlog delivery replays
                    // the uncovered range instead of skipping it.
                    OpenAction::FirstOpen {
                        row_id: session.volume_row_id,
                        journal_gen: session.journal_generation,
                        committed_usn: session.last_usn,
                    }
                } else {
                    // Matching journal_id: never clobber persisted resume_usn with advertised tail.
                    session.journal_active = true;
                    OpenAction::Matched
                }
            }
        };

        match action {
            OpenAction::Ignore { close_stray } => {
                if close_stray {
                    self.execute_commands(&[OutboundCommand::CloseJournal { ephemeral_id }]);
                }
            }
            OpenAction::Matched => {}
            OpenAction::FirstOpen {
                row_id,
                journal_gen,
                committed_usn,
            } => {
                let persisted =
                    self.pipeline
                        .set_journal_position(row_id, journal_id, committed_usn);
                let mut commands = Vec::new();
                let mut status_changed = false;
                {
                    let mut guard = self.state.lock();
                    let connected =
                        guard.running && guard.connection_state == ConnectionState::Active;
                    let globally_paused = guard.globally_paused;
                    let paused_drives = guard.paused_drives.clone();
                    let retry_interval = guard.retry_interval;
                    let Some(session) = guard.sessions_by_ephemeral.get_mut(&ephemeral_id.0) else {
                        return;
                    };
                    let drive_paused = globally_paused
                        || paused_drives.contains(&ascii_upper_u16(session.drive_letter));
                    let still_valid = connected
                        && session.volume_row_id == row_id
                        && session.journal_generation == journal_gen
                        && !drive_paused
                        && session.setting.enabled
                        && session.scan_complete
                        && !session.scan_active
                        && !session.reconciling;
                    if !still_valid {
                        // A newer request is under way, and closing would end its stream.
                        if connected && !session.journal_opening {
                            commands.push(OutboundCommand::CloseJournal { ephemeral_id });
                        }
                    } else if persisted {
                        session.journal_id = journal_id;
                        session.journal_active = true;
                    } else {
                        session.journal_active = false;
                        session.journal_opening = false;
                        session.journal_generation = session.journal_generation.wrapping_add(1);
                        schedule_retry_state_locked(&mut session.journal_retry, retry_interval);
                        commands.push(OutboundCommand::CloseJournal { ephemeral_id });
                        status_changed = true;
                    }
                }
                if !commands.is_empty() {
                    self.execute_commands(&commands);
                }
                if status_changed {
                    self.wake_cv.notify_all();
                    self.emit_status_if_changed();
                }
            }
            OpenAction::Mismatch { row_id } => {
                // Durably clear `scan_complete` and stale journal metadata BEFORE trusting
                // the replacement journal baseline or starting reconciliation.
                let invalidated = self.pipeline.invalidate_volume_for_reconciliation(row_id);
                let mut commands = vec![OutboundCommand::CloseJournal { ephemeral_id }];

                {
                    let mut guard = self.state.lock();
                    let protocol = guard.negotiated_version;
                    let connected =
                        guard.running && guard.connection_state == ConnectionState::Active;
                    let paused = guard.globally_paused;
                    let paused_drives = guard.paused_drives.clone();
                    let retry_interval = guard.retry_interval;
                    let mut attempt_seq = guard.scan_attempt_seq;
                    if let Some(session) = guard.sessions_by_ephemeral.get_mut(&ephemeral_id.0)
                        && session.volume_row_id == row_id
                    {
                        if !invalidated {
                            session.reconcile_failed = true;
                            session.pending_journal_baseline = None;
                            schedule_retry_locked(session, retry_interval);
                        } else {
                            session.recovery_pending = true;
                            session.pending_journal_baseline =
                                Some((journal_id, advertised_tail_usn));
                            if connected
                                && !paused
                                && !paused_drives.contains(&ascii_upper_u16(session.drive_letter))
                                && session.setting.enabled
                                && !session.scan_active
                            {
                                session.reconciling = true;
                                session.reconcile_failed = false;
                                session.scan_active = true;
                                session.scan_batch_failed = false;
                                session.awaiting_attempt_start =
                                    supports_scan_attempt_started(protocol);
                                attempt_seq = attempt_seq.wrapping_add(1);
                                session.attempt_id = attempt_seq;
                                commands.push(OutboundCommand::StartScan {
                                    ephemeral_id,
                                    flags: K_START_VOLUME_SCAN_LOW_PRIORITY,
                                    cursor: Vec::new(),
                                    protocol,
                                });
                                session.begin_reconciliation_pass(&self.pipeline);
                            }
                        }
                    }
                    guard.scan_attempt_seq = attempt_seq;
                }

                self.update_bulk_scan_flag();
                self.execute_commands(&commands);
                self.wake_cv.notify_all();
                self.emit_status_if_changed();
            }
        }
    }

    fn on_journal_batch(&self, ephemeral_id: VolumeId, next_usn: u64, records: Vec<UsnDeltaV2>) {
        let is_empty = records.is_empty();
        self.handle_journal_batch(ephemeral_id, next_usn, is_empty, |row_id| {
            self.pipeline.apply_usn_batch_v2(row_id, &records)
        });
    }

    fn on_journal_batch_v3(&self, ephemeral_id: VolumeId, next_usn: u64, records: Vec<UsnDeltaV3>) {
        let is_empty = records.is_empty();
        self.handle_journal_batch(ephemeral_id, next_usn, is_empty, |row_id| {
            self.pipeline.apply_usn_batch_v3(row_id, &records)
        });
    }

    fn handle_journal_batch(
        &self,
        ephemeral_id: VolumeId,
        next_usn: u64,
        records_empty: bool,
        apply_fn: impl FnOnce(VolumeRowId) -> bool,
    ) {
        let (row_id, journal_id, journal_gen, prev_usn) = {
            let guard = self.state.lock();
            if !guard.running || guard.connection_state != ConnectionState::Active {
                return;
            }
            let Some(session) = guard.sessions_by_ephemeral.get(&ephemeral_id.0) else {
                return;
            };
            if guard.is_drive_paused(session.drive_letter)
                || !session.setting.enabled
                || !session.journal_active
                || session.journal_id == 0
                || session.scan_active
                || session.reconciling
            {
                return;
            }
            (
                session.volume_row_id,
                session.journal_id,
                session.journal_generation,
                session.last_usn,
            )
        };

        if !records_empty && !apply_fn(row_id) {
            self.trigger_reconciliation_on_journal_failure(ephemeral_id, true);
            return;
        }

        // Fence against concurrent stream retirement (pause/disable/close/reconcile/disconnect)
        // before advancing durable progress.
        let still_live = {
            let guard = self.state.lock();
            guard.running
                && guard.connection_state == ConnectionState::Active
                && guard
                    .sessions_by_ephemeral
                    .get(&ephemeral_id.0)
                    .is_some_and(|session| {
                        session.volume_row_id == row_id
                            && session.journal_generation == journal_gen
                            && session.journal_active
                            && session.journal_id == journal_id
                            && !guard.is_drive_paused(session.drive_letter)
                            && session.setting.enabled
                            && !session.scan_active
                            && !session.reconciling
                    })
        };
        if !still_live {
            return;
        }

        let target_usn = next_usn.max(prev_usn);
        let pos_ok = self
            .pipeline
            .set_journal_position(row_id, journal_id, target_usn);

        if !pos_ok {
            let mut close_needed = false;
            {
                let mut guard = self.state.lock();
                let retry_interval = guard.retry_interval;
                let connected = guard.running && guard.connection_state == ConnectionState::Active;
                if let Some(session) = guard.sessions_by_ephemeral.get_mut(&ephemeral_id.0)
                    && session.volume_row_id == row_id
                    && session.journal_generation == journal_gen
                    && session.journal_active
                {
                    // Do NOT advance `session.last_usn` past an unpersisted checkpoint; close
                    // the stream and retry from the last durably stored `last_usn`.
                    session.journal_active = false;
                    session.journal_opening = false;
                    session.journal_generation = session.journal_generation.wrapping_add(1);
                    schedule_retry_state_locked(&mut session.journal_retry, retry_interval);
                    close_needed = connected;
                }
            }
            if close_needed {
                self.execute_commands(&[OutboundCommand::CloseJournal { ephemeral_id }]);
            }
            self.wake_cv.notify_all();
            self.emit_status_if_changed();
            return;
        }

        let mut cleared_degraded = false;
        {
            let mut guard = self.state.lock();
            if let Some(session) = guard.sessions_by_ephemeral.get_mut(&ephemeral_id.0)
                && session.volume_row_id == row_id
                && session.journal_generation == journal_gen
                && session.journal_active
            {
                session.last_usn = target_usn;
                // Only now: a stream that was closed meanwhile leaves the request to the next one.
                session.reconcile_now |= self.pipeline.take_rescan_request(row_id);
                if session.journal_retry.phase != RetryPhase::None
                    || session.journal_retry.attempt_count > 0
                {
                    session.journal_retry = RetryState::default();
                    cleared_degraded = true;
                }
            }
        }
        if cleared_degraded {
            self.emit_status_if_changed();
        }
        if !records_empty {
            self.maybe_publish_for_journal_update();
        }
    }

    fn on_journal_resume_invalid(&self, ephemeral_id: VolumeId) {
        self.trigger_reconciliation_on_journal_failure(ephemeral_id, false);
    }

    fn trigger_reconciliation_on_journal_failure(
        &self,
        ephemeral_id: VolumeId,
        close_open_journal: bool,
    ) {
        let (row_id, should_close, prior_attempts) = {
            let mut guard = self.state.lock();
            if !guard.running || guard.connection_state != ConnectionState::Active {
                return;
            }
            let globally_paused = guard.globally_paused;
            let paused_drives = guard.paused_drives.clone();
            let Some(session) = guard.sessions_by_ephemeral.get_mut(&ephemeral_id.0) else {
                return;
            };
            let drive_paused =
                globally_paused || paused_drives.contains(&ascii_upper_u16(session.drive_letter));
            if drive_paused
                || !session.setting.enabled
                || (!session.journal_active && !session.journal_opening)
            {
                return;
            }
            let should_close =
                close_open_journal && (session.journal_active || session.journal_opening);
            let prior = session.journal_retry.attempt_count;
            session.journal_retry.attempt_count =
                session.journal_retry.attempt_count.saturating_add(1);
            session.journal_active = false;
            session.journal_opening = false;
            session.journal_generation = session.journal_generation.wrapping_add(1);
            session.pending_journal_baseline = None;
            session.scan_complete = false;
            session.scan_cursor.clear();
            session.journal_id = 0;
            session.last_usn = 0;
            (session.volume_row_id, should_close, prior)
        };

        let invalidated = self.pipeline.invalidate_volume_for_reconciliation(row_id);
        let mut commands = Vec::new();
        if should_close {
            commands.push(OutboundCommand::CloseJournal { ephemeral_id });
        }

        {
            let mut guard = self.state.lock();
            let protocol = guard.negotiated_version;
            let connected = guard.running && guard.connection_state == ConnectionState::Active;
            let paused = guard.globally_paused;
            let paused_drives = guard.paused_drives.clone();
            let retry_interval = guard.retry_interval;
            let mut attempt_seq = guard.scan_attempt_seq;
            if let Some(session) = guard.sessions_by_ephemeral.get_mut(&ephemeral_id.0)
                && session.volume_row_id == row_id
            {
                session.recovery_pending |= invalidated;
                let eligible = connected
                    && !paused
                    && !paused_drives.contains(&ascii_upper_u16(session.drive_letter))
                    && session.setting.enabled
                    && !session.scan_active;
                if invalidated && prior_attempts == 0 && eligible {
                    session.reconciling = true;
                    session.reconcile_failed = false;
                    session.scan_active = true;
                    session.scan_batch_failed = false;
                    session.awaiting_attempt_start = supports_scan_attempt_started(protocol);
                    attempt_seq = attempt_seq.wrapping_add(1);
                    session.attempt_id = attempt_seq;
                    commands.push(OutboundCommand::StartScan {
                        ephemeral_id,
                        flags: K_START_VOLUME_SCAN_LOW_PRIORITY,
                        cursor: Vec::new(),
                        protocol,
                    });
                    session.begin_reconciliation_pass(&self.pipeline);
                } else {
                    // Repeated journal stream failure or failed durable invalidation: back off
                    // with capped retries instead of spinning in a tight recovery loop.
                    session.reconcile_failed = true;
                    schedule_retry_locked(session, retry_interval);
                }
            }
            guard.scan_attempt_seq = attempt_seq;
        }

        self.update_bulk_scan_flag();
        self.execute_commands(&commands);
        self.wake_cv.notify_all();
        self.emit_status_if_changed();
    }

    /// Invoked by `IdleManager` before dropping the privileged pipe on idle.
    pub fn on_idle_drop(&self) {
        {
            let mut guard = self.state.lock();
            guard.idle_drop_pending = true;
            for session in guard.sessions_by_ephemeral.values_mut() {
                if session.scan_active {
                    session.retry.phase = RetryPhase::AwaitingIdleDrop;
                }
            }
        }
        self.connection.drop_for_idle();
    }

    /// Test helper: synthesizes a `VolumeList` frame delivery using a deterministic
    /// `VolumeKey` for each `VolumeInfo` when running headless unit tests.
    pub fn inject_volume_list_for_testing(&self, volumes: Vec<VolumeInfo>, test_key: VolumeKey) {
        self.on_volume_list_with_resolver(volumes, &|_| Some(test_key));
    }

    /// Test helper: stands in for an established connection to the service.
    #[cfg(test)]
    pub(crate) fn mark_connected_for_testing(&self) {
        let mut guard = self.state.lock();
        guard.running = true;
        guard.connection_state = ConnectionState::Active;
    }

    /// Test helper: synthesizes a v1 USN batch delivery directly.
    pub fn inject_usn_v1_batch_for_testing(
        &self,
        ephemeral_id: VolumeId,
        next_usn: u64,
        records: &[ff_protocol::records::UsnDeltaV1],
    ) {
        let upgraded: Vec<UsnDeltaV2> = records.iter().map(upgrade_usn_delta_v1).collect();
        self.on_journal_batch(ephemeral_id, next_usn, upgraded);
    }

    fn scheduler_loop(&self) {
        while !self.stopping.load(Ordering::Acquire) {
            let mut commands = Vec::new();
            let mut run_maintenance = false;
            let mut status_changed = false;

            {
                let mut guard = self.state.lock();
                if !guard.running {
                    break;
                }

                let now = Instant::now();
                let active = guard.connection_state == ConnectionState::Active;
                if active && guard.is_relist_due(current_drive_mask(), now) {
                    commands.push(OutboundCommand::EnumerateVolumes);
                }
                let globally_paused = guard.globally_paused;
                let paused_drives = guard.paused_drives.clone();
                let protocol = guard.negotiated_version;
                let now_unix = current_unix_secs();
                let mut attempt_seq = guard.scan_attempt_seq;

                if active && !globally_paused {
                    let mut retry_wait: Option<Duration> = None;
                    for session in guard.sessions_by_ephemeral.values_mut() {
                        if paused_drives.contains(&ascii_upper_u16(session.drive_letter))
                            || !session.setting.enabled
                        {
                            continue;
                        }
                        if !session.scan_active
                            && matches!(
                                session.retry.phase,
                                RetryPhase::Immediate | RetryPhase::Scheduler
                            )
                            && let Some(due) = session.retry.next_retry_at
                        {
                            if now >= due {
                                session.retry.phase = RetryPhase::None;
                                session.retry.next_retry_at = None;
                                session.scan_active = true;
                                session.scan_batch_failed = false;
                                session.awaiting_attempt_start =
                                    supports_scan_attempt_started(protocol);
                                attempt_seq = attempt_seq.wrapping_add(1);
                                session.attempt_id = attempt_seq;
                                let cursor = if session.reconcile_failed
                                    || session.recovery_pending
                                    || session.rules_changed
                                {
                                    session.reconciling = true;
                                    session.reconcile_failed = false;
                                    session.begin_reconciliation_pass(&self.pipeline);
                                    Vec::new()
                                } else {
                                    let cursor_len =
                                        session.scan_cursor.len().min(K_SCAN_CURSOR_CAPACITY);
                                    session.scan_cursor[..cursor_len].to_vec()
                                };
                                commands.push(OutboundCommand::StartScan {
                                    ephemeral_id: session.ephemeral_id,
                                    flags: K_START_VOLUME_SCAN_LOW_PRIORITY,
                                    cursor,
                                    protocol,
                                });
                                status_changed = true;
                            } else {
                                let rem = due.saturating_duration_since(now);
                                retry_wait = Some(match retry_wait {
                                    Some(cur) => cur.min(rem),
                                    None => rem,
                                });
                            }
                        } else if session.scan_complete
                            && !session.scan_active
                            && !session.reconciling
                            && !session.journal_active
                            && !session.journal_opening
                            && matches!(
                                session.journal_retry.phase,
                                RetryPhase::Immediate | RetryPhase::Scheduler
                            )
                            && let Some(due) = session.journal_retry.next_retry_at
                        {
                            if now >= due {
                                session.journal_retry.phase = RetryPhase::None;
                                session.journal_retry.next_retry_at = None;
                                enqueue_journal_open_locked(session, &mut commands);
                                status_changed = true;
                            } else {
                                let rem = due.saturating_duration_since(now);
                                retry_wait = Some(match retry_wait {
                                    Some(cur) => cur.min(rem),
                                    None => rem,
                                });
                            }
                        }
                    }

                    let tick =
                        now.duration_since(guard.last_scheduler_tick) >= K_SCHEDULER_INTERVAL;
                    if tick {
                        guard.last_scheduler_tick = now;
                        run_maintenance = true;
                    }
                    if tick
                        || guard
                            .sessions_by_ephemeral
                            .values()
                            .any(|session| session.requested_reconciliation_is_due(now_unix))
                    {
                        for session in guard.sessions_by_ephemeral.values_mut() {
                            if paused_drives.contains(&ascii_upper_u16(session.drive_letter))
                                || !session.setting.enabled
                                || session.scan_active
                                || session.reconciling
                                || !session.scan_complete
                            {
                                continue;
                            }
                            let elapsed = now_unix.saturating_sub(session.last_reconciliation_time);
                            if elapsed >= K_RECONCILIATION_INTERVAL_SECS
                                || session.requested_reconciliation_is_due(now_unix)
                            {
                                session.reconcile_now = false;
                                if session.journal_active || session.journal_opening {
                                    commands.push(OutboundCommand::CloseJournal {
                                        ephemeral_id: session.ephemeral_id,
                                    });
                                    session.journal_active = false;
                                    session.journal_opening = false;
                                    session.journal_generation =
                                        session.journal_generation.wrapping_add(1);
                                }
                                session.pending_journal_baseline = None;
                                session.reconciling = true;
                                session.reconcile_failed = false;
                                session.scan_active = true;
                                session.scan_batch_failed = false;
                                session.awaiting_attempt_start =
                                    supports_scan_attempt_started(protocol);
                                attempt_seq = attempt_seq.wrapping_add(1);
                                session.attempt_id = attempt_seq;
                                session.begin_reconciliation_pass(&self.pipeline);
                                commands.push(OutboundCommand::StartScan {
                                    ephemeral_id: session.ephemeral_id,
                                    flags: K_START_VOLUME_SCAN_LOW_PRIORITY,
                                    cursor: Vec::new(),
                                    protocol,
                                });
                                status_changed = true;
                            }
                        }
                    }
                    guard.scan_attempt_seq = attempt_seq;

                    if commands.is_empty() && !run_maintenance && guard.running {
                        let wait_dur = retry_wait
                            .map(|d| d.min(Duration::from_secs(1)))
                            .unwrap_or(Duration::from_secs(1));
                        let _ = self.wake_cv.wait_for(&mut guard, wait_dur);
                    }
                } else if commands.is_empty() && !run_maintenance && guard.running {
                    let _ = self.wake_cv.wait_for(&mut guard, Duration::from_secs(1));
                }
            }

            if !commands.is_empty() {
                self.update_bulk_scan_flag();
                self.execute_commands(&commands);
            }
            if run_maintenance {
                let cb = self.callbacks.lock().on_maintenance.clone();
                if let Some(cb) = cb {
                    cb(&self.pipeline);
                }
            }
            if status_changed {
                self.emit_status_if_changed();
            }
        }
    }

    fn execute_commands(&self, commands: &[OutboundCommand]) {
        if commands.is_empty() {
            return;
        }
        let _req_guard = self.request_mutex.lock();
        #[cfg(test)]
        self.sent_commands.lock().extend_from_slice(commands);
        for cmd in commands {
            match cmd {
                OutboundCommand::EnumerateVolumes => {
                    let _ = self
                        .connection
                        .send_request(MessageType::EnumerateVolumes.to_u16(), &[]);
                }
                OutboundCommand::StartScan {
                    ephemeral_id,
                    flags,
                    cursor,
                    protocol,
                } => {
                    let req = StartVolumeScanRequest {
                        volume_id: *ephemeral_id,
                        flags: *flags,
                        resume_cursor: cursor.clone(),
                    };
                    let encoded = if protocol.major <= 1 {
                        req.encode_v1()
                    } else {
                        req.encode()
                    };
                    if let Some(payload) = encoded {
                        let _ = self
                            .connection
                            .send_request(MessageType::StartVolumeScan.to_u16(), &payload);
                    }
                }
                OutboundCommand::StopScan { ephemeral_id } => {
                    let payload = StopVolumeScanRequest {
                        volume_id: *ephemeral_id,
                    }
                    .to_le_bytes();
                    let _ = self
                        .connection
                        .send_request(MessageType::StopVolumeScan.to_u16(), &payload);
                }
                OutboundCommand::OpenJournal {
                    ephemeral_id,
                    resume_usn,
                } => {
                    let payload = OpenUsnJournalRequest {
                        volume_id: *ephemeral_id,
                        resume_usn: *resume_usn,
                    }
                    .to_le_bytes();
                    let _ = self
                        .connection
                        .send_request(MessageType::OpenUsnJournal.to_u16(), &payload);
                }
                OutboundCommand::CloseJournal { ephemeral_id } => {
                    let payload = CloseUsnJournalRequest {
                        volume_id: *ephemeral_id,
                    }
                    .to_le_bytes();
                    let _ = self
                        .connection
                        .send_request(MessageType::CloseUsnJournal.to_u16(), &payload);
                }
                OutboundCommand::ResetScanAuthority => {
                    self.connection.reset_for_scan_authority();
                }
            }
        }
    }

    fn update_bulk_scan_flag(&self) {
        let _order = self.bulk_scan_flag_mutex.lock();
        let scanning = self
            .state
            .lock()
            .sessions_by_ephemeral
            .values()
            .any(|s| s.scan_active);
        self.pipeline.set_bulk_scan_active(scanning);
    }

    fn maybe_publish_for_journal_update(&self) {
        let publish_now = {
            let mut guard = self.state.lock();
            let now = Instant::now();
            if now.duration_since(guard.last_snapshot_publish) >= K_BATCH_PUBLISH_INTERVAL {
                guard.last_snapshot_publish = now;
                true
            } else {
                false
            }
        };
        if publish_now {
            self.publish_snapshot();
        }
    }

    fn publish_snapshot(&self) {
        let cb = self.callbacks.lock().on_snapshot_publish.clone();
        if let Some(cb) = cb {
            cb();
        }
    }

    fn emit_status_if_changed(&self) {
        let changed = {
            let mut guard = self.state.lock();
            let current = guard.build_volume_statuses();
            if current == guard.last_emitted_statuses {
                None
            } else {
                guard.last_emitted_statuses = current.clone();
                Some(current)
            }
        };
        if let Some(statuses) = changed {
            let cb = self.callbacks.lock().on_volume_status_change.clone();
            if let Some(cb) = cb {
                cb(&statuses);
            }
        }
    }

    #[doc(hidden)]
    pub fn set_retry_interval_for_testing(&self, interval: Duration) {
        self.state.lock().retry_interval = interval;
        self.wake_cv.notify_all();
    }

    #[doc(hidden)]
    #[must_use]
    pub fn session_journal_state_for_testing(
        &self,
        ephemeral_id: VolumeId,
    ) -> Option<SessionJournalSnapshot> {
        let guard = self.state.lock();
        guard
            .sessions_by_ephemeral
            .get(&ephemeral_id.0)
            .map(|s| SessionJournalSnapshot {
                journal_opening: s.journal_opening,
                journal_active: s.journal_active,
                journal_id: s.journal_id,
                last_usn: s.last_usn,
                advertised_tail_usn: s.advertised_tail_usn,
                scan_complete: s.scan_complete,
                scan_active: s.scan_active,
                reconciling: s.reconciling,
                reconcile_failed: s.reconcile_failed,
                retry_attempts: s.retry.attempt_count,
                journal_retry_attempts: s.journal_retry.attempt_count,
            })
    }
}

fn schedule_retry_state_locked(retry: &mut RetryState, retry_interval: Duration) {
    if retry.phase != RetryPhase::AwaitingIdleDrop {
        if retry.attempt_count < K_MAX_FAILED_SCAN_RETRIES {
            retry.phase = RetryPhase::Immediate;
            retry.attempt_count += 1;
            retry.next_retry_at = Some(Instant::now() + retry_interval);
        } else {
            retry.phase = RetryPhase::Scheduler;
            retry.next_retry_at = Some(Instant::now() + K_SCHEDULER_INTERVAL);
        }
    }
}

fn schedule_retry_locked(session: &mut VolumeSession, retry_interval: Duration) {
    schedule_retry_state_locked(&mut session.retry, retry_interval);
}

fn enqueue_journal_open_locked(session: &mut VolumeSession, commands: &mut Vec<OutboundCommand>) {
    if session.journal_active || session.journal_opening {
        return;
    }
    session.journal_opening = true;
    session.journal_generation = session.journal_generation.wrapping_add(1);
    commands.push(OutboundCommand::OpenJournal {
        ephemeral_id: session.ephemeral_id,
        resume_usn: session.last_usn,
    });
}

fn enqueue_session_activation(
    pipeline: &IndexPipeline,
    session: &mut VolumeSession,
    protocol: ProtocolVersion,
    scan_attempt_seq: &mut u64,
    commands: &mut Vec<OutboundCommand>,
) {
    if !session.setting.enabled {
        return;
    }
    // A pause or reconnect ends the coverage of an unfinished reconciliation, so it starts over.
    // Going on from the cursor would not find what the old rules left out before it.
    let reconcile = session.recovery_pending
        || session.reconciling
        || session.reconcile_failed
        || session.rules_changed;
    if session.scan_complete && !reconcile {
        if !session.journal_active
            && !session.journal_opening
            && session.journal_retry.phase == RetryPhase::None
        {
            enqueue_journal_open_locked(session, commands);
        }
    } else if !session.scan_active {
        session.scan_active = true;
        session.scan_batch_failed = false;
        session.awaiting_attempt_start = supports_scan_attempt_started(protocol);
        *scan_attempt_seq = scan_attempt_seq.wrapping_add(1);
        session.attempt_id = *scan_attempt_seq;
        if reconcile {
            session.reconciling = true;
            session.reconcile_failed = false;
            session.scan_cursor.clear();
            session.begin_reconciliation_pass(pipeline);
        }
        let cursor_len = session.scan_cursor.len().min(K_SCAN_CURSOR_CAPACITY);
        commands.push(OutboundCommand::StartScan {
            ephemeral_id: session.ephemeral_id,
            flags: K_START_VOLUME_SCAN_LOW_PRIORITY,
            cursor: session.scan_cursor[..cursor_len].to_vec(),
            protocol,
        });
    }
}

fn find_setting_for_drive(settings: &[VolumeSetting], drive_letter: u16) -> VolumeSetting {
    match char::from_u32(u32::from(drive_letter)) {
        Some(letter) if letter.is_ascii_alphabetic() => VolumeSetting::for_drive(settings, letter),
        _ => VolumeSetting::default(),
    }
}

const fn ascii_upper_u16(ch: u16) -> u16 {
    if ch >= b'a' as u16 && ch <= b'z' as u16 {
        ch - 32
    } else {
        ch
    }
}

fn current_drive_mask() -> u32 {
    // SAFETY: `GetLogicalDrives` takes no pointers and returns a 26-bit drive mask.
    unsafe { GetLogicalDrives() }
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use ff_protocol::records::MftRecordFixedV2;

    use super::*;

    /// Without the service no drive has a session, yet the crawler indexes the mounted ones.
    #[test]
    fn only_drives_that_are_gone_are_offered_to_be_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let pipeline = Arc::new(IndexPipeline::new());
        assert!(pipeline.open(&dir.path().join("index.db").to_string_lossy(), None));
        let manager =
            VolumeSessionManager::new(Arc::new(PrivilegedConnection::new()), Arc::clone(&pipeline));
        let mounted = pipeline.resolve_volume(&VolumeKey::new([6u8; 16], 6));
        let gone = pipeline.resolve_volume(&VolumeKey::new([7u8; 16], 7));
        let root = MftRecordV2 {
            fixed: MftRecordFixedV2 {
                file_reference_number: 5,
                parent_file_reference_number: 5,
                file_attributes: 0x10,
                file_name_length_chars: 1,
                ..Default::default()
            },
            file_name: vec![b'.' as u16],
        };
        for row in [mounted, gone] {
            assert!(pipeline.apply_mft_batch_v2(row, std::slice::from_ref(&root)));
        }
        assert!(pipeline.set_volume_available(gone, false, 1));
        let offered = || {
            let volumes = manager.get_unavailable_volumes();
            volumes.iter().map(|v| v.volume_row_id).collect::<Vec<_>>()
        };

        assert_eq!(offered(), [gone.0]);
        assert_eq!(
            manager.forget_unavailable_volume(mounted.0),
            ForgetUnavailableVolumeStatus::VolumeAvailable
        );
        assert_eq!(
            manager.forget_unavailable_volume(gone.0),
            ForgetUnavailableVolumeStatus::Removed
        );
        assert_eq!(offered(), Vec::<i64>::new());
    }

    #[test]
    fn volume_session_manager_ordering_barrier_discards_batches_until_attempt_started() {
        let conn = Arc::new(PrivilegedConnection::new());
        let pipe_pipeline = Arc::new(IndexPipeline::new());
        let temp_db = std::env::temp_dir().join(format!(
            "ff_vsm_test_{}_{}.db",
            std::process::id(),
            current_unix_secs()
        ));
        assert!(pipe_pipeline.open(&temp_db.to_string_lossy(), None));

        let mgr = VolumeSessionManager::new(conn, Arc::clone(&pipe_pipeline));
        {
            let mut guard = mgr.state.lock();
            guard.running = true;
            guard.connection_state = ConnectionState::Active;
            guard.negotiated_version = ProtocolVersion { major: 3, minor: 0 };
        }

        let key = VolumeKey::new([7u8; 16], 0xDEAD_BEEF);
        let row_id = pipe_pipeline.resolve_volume(&key);
        assert!(row_id.0 > 0);

        mgr.inject_volume_list_for_testing(
            vec![VolumeInfo {
                id: VolumeId(42),
                drive_letter: b'Z' as u16,
            }],
            key,
        );

        let root_name: Vec<u16> = "Z:".encode_utf16().collect();
        let stale_name: Vec<u16> = "stale.txt".encode_utf16().collect();
        let fresh_name: Vec<u16> = "fresh.txt".encode_utf16().collect();

        // Before ScanAttemptStarted, batches must be discarded by the ordering barrier.
        mgr.on_scan_batch_v2(
            VolumeId(42),
            vec![1, 2, 3],
            vec![
                MftRecordV2 {
                    fixed: MftRecordFixedV2 {
                        file_reference_number: 5,
                        parent_file_reference_number: 5,
                        file_attributes: 0x10,
                        file_name_length_chars: root_name.len() as u16,
                        ..Default::default()
                    },
                    file_name: root_name.clone(),
                },
                MftRecordV2 {
                    fixed: MftRecordFixedV2 {
                        file_reference_number: 100,
                        parent_file_reference_number: 5,
                        file_attributes: 0x20,
                        file_name_length_chars: stale_name.len() as u16,
                        ..Default::default()
                    },
                    file_name: stale_name,
                },
            ],
        );
        assert!(!pipe_pipeline.has_indexed_entries());

        // Deliver ScanAttemptStarted; subsequent batch is committed.
        mgr.on_scan_attempt_started(VolumeId(42));
        mgr.on_scan_batch_v2(
            VolumeId(42),
            vec![4, 5],
            vec![
                MftRecordV2 {
                    fixed: MftRecordFixedV2 {
                        file_reference_number: 5,
                        parent_file_reference_number: 5,
                        file_attributes: 0x10,
                        file_name_length_chars: root_name.len() as u16,
                        ..Default::default()
                    },
                    file_name: root_name,
                },
                MftRecordV2 {
                    fixed: MftRecordFixedV2 {
                        file_reference_number: 101,
                        parent_file_reference_number: 5,
                        file_attributes: 0x20,
                        size_bytes: 128,
                        allocated_size_bytes: 4096,
                        creation_time: 10,
                        last_modified_time: 20,
                        last_access_time: 30,
                        file_name_length_chars: fresh_name.len() as u16,
                    },
                    file_name: fresh_name,
                },
            ],
        );
        assert!(pipe_pipeline.has_indexed_entries());

        pipe_pipeline.close();
        let _ = std::fs::remove_file(&temp_db);
        let _ = std::fs::remove_file(temp_db.with_extension("db-wal"));
        let _ = std::fs::remove_file(temp_db.with_extension("db-shm"));
    }

    const K_J5_VOLUME: VolumeId = VolumeId(42);
    const K_J5_OLD_JOURNAL: u64 = 1001;
    const K_J5_NEW_JOURNAL: u64 = 2002;
    /// More than one removal chunk, so a restart can land between two committed chunks.
    const K_J5_GONE_FILES: u64 = 5_200;

    fn j5_key() -> VolumeKey {
        VolumeKey::new([0x15; 16], 0x1515_0001)
    }

    fn j5_record(frn: u64, parent: u64, name: &str, dir: bool) -> MftRecordV2 {
        let file_name: Vec<u16> = name.encode_utf16().collect();
        MftRecordV2 {
            fixed: MftRecordFixedV2 {
                file_reference_number: frn,
                parent_file_reference_number: parent,
                file_attributes: if dir { 0x10 } else { 0x20 },
                size_bytes: 64,
                allocated_size_bytes: 4096,
                file_name_length_chars: file_name.len() as u16,
                ..Default::default()
            },
            file_name,
        }
    }

    /// What the disk holds once the pre-gap files are gone, split into the two scan batches.
    fn j5_present() -> [Vec<MftRecordV2>; 2] {
        [
            vec![
                j5_record(5, 5, "Z:", true),
                j5_record(10, 5, "Dir", true),
                j5_record(11, 10, "keep_a.txt", false),
            ],
            vec![j5_record(12, 10, "keep_b.txt", false)],
        ]
    }

    struct J5Engine {
        pipeline: Arc<IndexPipeline>,
        manager: VolumeSessionManager,
        row: VolumeRowId,
    }

    impl J5Engine {
        fn open(db: &std::path::Path) -> Self {
            let pipeline = Arc::new(IndexPipeline::new());
            assert!(pipeline.open(&db.to_string_lossy(), None));
            let row = pipeline.resolve_volume(&j5_key());
            let manager = VolumeSessionManager::new(
                Arc::new(PrivilegedConnection::new()),
                Arc::clone(&pipeline),
            );
            {
                let mut guard = manager.state.lock();
                guard.running = true;
                guard.connection_state = ConnectionState::Active;
                guard.negotiated_version = ProtocolVersion { major: 3, minor: 0 };
            }
            Self {
                pipeline,
                manager,
                row,
            }
        }

        fn connect(&self) {
            self.manager.inject_volume_list_for_testing(
                vec![VolumeInfo {
                    id: K_J5_VOLUME,
                    drive_letter: b'Z' as u16,
                }],
                j5_key(),
            );
        }

        fn state(&self) -> SessionJournalSnapshot {
            self.manager
                .session_journal_state_for_testing(K_J5_VOLUME)
                .expect("session")
        }

        fn session_cursor(&self) -> Vec<u8> {
            self.manager.state.lock().sessions_by_ephemeral[&K_J5_VOLUME.0]
                .scan_cursor
                .clone()
        }

        /// Plays a service that honours the resume cursor: the cursor counts delivered batches.
        fn serve_scan(&self, stop_after: Option<usize>) {
            assert!(self.state().scan_active, "a scan must have been requested");
            let start = self.session_cursor().first().copied().unwrap_or(0) as usize;
            self.manager.on_scan_attempt_started(K_J5_VOLUME);
            for (index, batch) in j5_present().into_iter().enumerate().skip(start) {
                if stop_after == Some(index) {
                    return;
                }
                self.manager
                    .on_scan_batch_v2(K_J5_VOLUME, vec![index as u8 + 1], batch);
            }
            self.manager.on_scan_complete(K_J5_VOLUME);
        }

        fn names(&self) -> Vec<String> {
            let req = ff_protocol::ui_protocol::IndexedSearchRequest {
                request_id: 1,
                scope: 3,
                sort_field: 0,
                descending: false,
                max_results: 100,
                query: ".txt".encode_utf16().collect(),
                scope_path: Vec::new(),
            };
            let collect = |timings: Option<&mut crate::index_pipeline::SearchTimings>| {
                let mut names: Vec<String> = self
                    .pipeline
                    .search_indexed(&req, timings, None)
                    .candidates
                    .iter()
                    .map(|c| String::from_utf16_lossy(&c.name))
                    .collect();
                names.sort();
                names
            };
            let live = collect(Some(&mut crate::index_pipeline::SearchTimings {
                detailed_diagnostics: true,
                ..Default::default()
            }));
            assert!(self.pipeline.rebuild_compact_index(None));
            let compact = collect(None);
            assert_eq!(live, compact, "live and compact results must agree");
            live
        }
    }

    /// Seeds a complete index that still lists files deleted during the journal gap, then reports
    /// the replacement journal so recovery begins.
    fn j5_begin_recovery(db: &std::path::Path) -> J5Engine {
        let engine = J5Engine::open(db);
        let mut seeded: Vec<MftRecordV2> = j5_present().concat();
        seeded.extend(
            (0..K_J5_GONE_FILES)
                .map(|i| j5_record(1_000 + i, 10, &format!("gone_{i:05}.txt"), false)),
        );
        assert!(engine.pipeline.apply_mft_batch_v2(engine.row, &seeded));
        assert!(engine.pipeline.mark_scan_complete(engine.row));
        assert!(
            engine
                .pipeline
                .set_journal_position(engine.row, K_J5_OLD_JOURNAL, 5_000)
        );
        engine.connect();
        engine
            .manager
            .on_journal_opened(K_J5_VOLUME, K_J5_NEW_JOURNAL, 42);
        assert!(engine.state().reconciling);
        engine
    }

    fn j5_assert_recovers(db: &std::path::Path, case: &str) {
        let engine = J5Engine::open(db);
        let before = engine.pipeline.get_volume_metadata(engine.row).unwrap();
        assert!(!before.scan_complete, "{case}: coverage is unproven");
        engine.connect();
        engine.serve_scan(None);
        let after = engine.pipeline.get_volume_metadata(engine.row).unwrap();
        assert!(after.scan_complete, "{case}: recovery must finish");

        let clean_dir = tempfile::tempdir().expect("tempdir");
        let clean = J5Engine::open(&clean_dir.path().join("clean.db"));
        clean.connect();
        clean.serve_scan(None);
        assert_eq!(
            after.entry_count,
            clean
                .pipeline
                .get_volume_metadata(clean.row)
                .unwrap()
                .entry_count,
            "{case}: a complete baseline must not keep pre-gap deletions"
        );
        assert_eq!(engine.names(), clean.names(), "{case}");
        clean.pipeline.close();
        engine.pipeline.close();

        // The next start trusts the finished baseline and opens the journal instead of rescanning.
        let next = J5Engine::open(db);
        next.connect();
        let state = next.state();
        assert!(state.journal_opening && !state.scan_active, "{case}");
        next.pipeline.close();
    }

    #[test]
    fn folder_moved_out_of_an_excluded_place_asks_for_a_scan() {
        let dir = tempfile::tempdir().expect("tempdir");
        let engine = J5Engine::open(&dir.path().join("moved.db"));
        engine.pipeline.set_volume_rules(
            engine.row,
            VolumeSetting {
                key: "Z:\\".to_owned(),
                enabled: true,
                rules: vec![ff_protocol::settings::DirectoryRule {
                    path: "Z:\\Secret".to_owned(),
                    include: false,
                }],
            },
        );
        let rows = [
            j5_record(5, 5, ".", true),
            j5_record(10, 5, "Work", true),
            j5_record(11, 10, "known", true),
        ];
        assert!(engine.pipeline.apply_mft_batch_v2(engine.row, &rows));
        let step = |id: u64, parent: u64, name: &str, reason: u32| {
            let file_name: Vec<u16> = name.encode_utf16().collect();
            let delta = UsnDeltaV2 {
                fixed: ff_protocol::records::UsnDeltaFixedV2 {
                    file_reference_number: id,
                    parent_file_reference_number: parent,
                    reason,
                    file_attributes: 0x10,
                    field_mask: ff_protocol::records::K_USN_FIELD_MASK_ALL,
                    file_name_length_chars: file_name.len() as u16,
                    ..Default::default()
                },
                file_name,
            };
            assert!(engine.pipeline.apply_usn_batch_v2(engine.row, &[delta]));
            engine.pipeline.take_rescan_request(engine.row)
        };
        const RENAMED: u32 = 0x2000;
        assert!(!step(30, 10, "new, then renamed", 0x100 | RENAMED));
        assert!(!step(20, 5, "Secret", RENAMED), "still left out");
        assert!(!step(21, 20, "proj", RENAMED), "still left out");
        assert!(!step(23, 20, "hidden.txt", 0x100));
        assert!(!step(24, 21, "deeper.txt", 0x100));
        assert!(engine.names().is_empty(), "nothing of it is found");
        assert!(step(21, 10, "proj", RENAMED), "came out");
        // Kept open since it was created, with no row left to show that it was there before.
        assert!(!step(28, 5, "Secret", 0x100));
        assert!(!step(29, 28, "in it.txt", 0x100));
        assert!(step(28, 5, "Public", 0x100 | RENAMED), "came out");
        assert!(!step(28, 5, "Public 2", 0x100 | RENAMED), "only once");
        // Its row goes only when a later record brings the excluded folder back.
        assert!(!step(31, 5, "Secret", 0x100));
        assert!(!step(32, 31, "sub", 0x100));
        assert!(!step(31, 5, "Secret", 0x8000));
        assert!(step(32, 10, "sub", 0x100 | RENAMED), "came out");
        engine.pipeline.unload_volume_from_projection(engine.row);
        assert!(!step(11, 10, "known2", RENAMED), "was indexed all along");
        assert!(!step(22, 20, "other", RENAMED), "still left out");
        assert!(step(22, 10, "other", RENAMED), "came out");

        // Kept open since it was created, so that the record still tells of the creation.
        assert!(!step(25, 20, "held", 0x100));
        assert!(step(25, 10, "held", 0x100 | RENAMED), "came out");

        // Moves within the excluded place, also between folders whose rows remain.
        assert!(!step(26, 20, "one", RENAMED));
        assert!(!step(27, 26, "two", RENAMED));
        assert!(!step(27, 20, "two", RENAMED));
        assert!(step(27, 10, "two", RENAMED), "came out");
        engine.pipeline.close();
    }

    #[test]
    fn late_journal_answer_does_not_close_the_stream_in_use() {
        let dir = tempfile::tempdir().expect("tempdir");
        let engine = J5Engine::open(&dir.path().join("late.db"));
        assert!(
            engine
                .pipeline
                .apply_mft_batch_v2(engine.row, &j5_present().concat())
        );
        assert!(engine.pipeline.mark_scan_complete(engine.row));
        assert!(
            engine
                .pipeline
                .set_journal_position(engine.row, K_J5_OLD_JOURNAL, 5_000)
        );
        engine.connect();
        assert!(engine.state().journal_opening);
        engine.manager.set_paused(true);
        engine.manager.set_paused(false);
        engine.manager.sent_commands.lock().clear();
        for _ in 0..2 {
            engine
                .manager
                .on_journal_opened(K_J5_VOLUME, K_J5_OLD_JOURNAL, 5_000);
            assert!(engine.state().journal_active);
        }
        let sent = engine.manager.sent_commands.lock().clone();
        assert!(sent.is_empty(), "{sent:?}");
        engine.manager.on_journal_batch(K_J5_VOLUME, 6_000, vec![]);
        assert!(!engine.manager.state.lock().sessions_by_ephemeral[&K_J5_VOLUME.0].reconcile_now);

        // A stream that nobody wants is still closed.
        engine.manager.set_paused(true);
        engine.manager.sent_commands.lock().clear();
        engine
            .manager
            .on_journal_opened(K_J5_VOLUME, K_J5_OLD_JOURNAL, 5_000);
        assert!(matches!(
            engine.manager.sent_commands.lock()[..],
            [OutboundCommand::CloseJournal { .. }]
        ));
        engine.pipeline.close();
    }

    #[test]
    fn j5_recovery_survives_restart_after_invalidation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("j5.db");
        j5_begin_recovery(&db).pipeline.close();
        j5_assert_recovers(&db, "after invalidation");
    }

    #[test]
    fn j5_recovery_survives_restart_after_partial_cursor() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("j5.db");
        let engine = j5_begin_recovery(&db);
        engine.serve_scan(Some(1));
        engine.pipeline.close();
        j5_assert_recovers(&db, "after a partial cursor");
    }

    #[test]
    fn j5_recovery_survives_restart_after_removal_chunk() {
        use crate::index_pipeline::VolumeWriteFaultBoundary;
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("j5.db");
        let engine = j5_begin_recovery(&db);
        engine
            .pipeline
            .set_volume_write_fault_injector(Some(Arc::new(|boundary, _| {
                boundary == VolumeWriteFaultBoundary::ReconciliationRemoveChunk { chunk_index: 1 }
            })));
        engine.serve_scan(None);
        let left = engine
            .pipeline
            .get_volume_metadata(engine.row)
            .unwrap()
            .entry_count;
        assert_eq!(left, 4 + K_J5_GONE_FILES - 5_000);
        engine.pipeline.close();
        j5_assert_recovers(&db, "after one removal chunk");
    }

    #[test]
    fn j5_recovery_survives_restart_after_completion_failure() {
        use crate::index_pipeline::VolumeWriteFaultBoundary;
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("j5.db");
        let engine = j5_begin_recovery(&db);
        engine
            .pipeline
            .set_volume_write_fault_injector(Some(Arc::new(|boundary, _| {
                boundary == VolumeWriteFaultBoundary::SetLastReconciliationTime
            })));
        engine.serve_scan(None);
        assert!(engine.state().reconcile_failed);
        engine.pipeline.close();
        j5_assert_recovers(&db, "after a failed completion write");
    }

    /// Evidence gathered under the old rules must not finish the recovery.
    #[test]
    fn j5_recovery_survives_a_rule_edit_and_restart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("j5.db");
        let engine = j5_begin_recovery(&db);
        engine.serve_scan(Some(1));
        engine.pipeline.set_volume_rules(
            engine.row,
            VolumeSetting {
                key: "Z:".to_owned(),
                enabled: true,
                rules: vec![ff_protocol::settings::DirectoryRule {
                    path: "Z:\\Other".to_owned(),
                    include: false,
                }],
            },
        );
        engine.manager.on_scan_complete(K_J5_VOLUME);
        assert!(engine.state().reconcile_failed);
        engine.pipeline.close();
        j5_assert_recovers(&db, "after a rule edit");
    }

    /// A pause interrupts coverage, so resuming must cover the volume again from the start.
    #[test]
    fn j5_recovery_survives_pause_and_resume() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("j5.db");
        let engine = j5_begin_recovery(&db);
        engine.serve_scan(Some(1));
        engine.manager.set_paused(true);
        engine.manager.set_paused(false);
        let state = engine.state();
        assert!(state.scan_active && state.reconciling);
        assert!(engine.session_cursor().is_empty(), "recovery has no cursor");
        engine.serve_scan(None);
        assert_eq!(engine.names(), ["keep_a.txt", "keep_b.txt"]);
        engine.pipeline.close();
    }

    #[test]
    fn j5_first_scan_checkpoint_still_resumes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("j5.db");
        let engine = J5Engine::open(&db);
        engine.connect();
        engine.serve_scan(Some(1));
        engine.pipeline.close();

        let engine = J5Engine::open(&db);
        engine.connect();
        let state = engine.state();
        assert!(state.scan_active && !state.reconciling);
        assert_eq!(engine.session_cursor(), [1], "first scans keep progress");
        engine.serve_scan(None);
        assert_eq!(engine.names(), ["keep_a.txt", "keep_b.txt"]);
        engine.pipeline.close();
    }

    /// Files left out by a rule that is gone when the scan ends must be fetched after all.
    #[test]
    fn a_rule_edit_during_the_first_scan_leads_to_another_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let engine = J5Engine::open(&dir.path().join("rules.db"));
        engine.connect();
        engine.serve_scan(Some(1));
        let excluding = VolumeSetting {
            key: "Z:".to_owned(),
            enabled: true,
            rules: vec![ff_protocol::settings::DirectoryRule {
                path: "Z:\\Other".to_owned(),
                include: false,
            }],
        };
        engine
            .manager
            .state
            .lock()
            .sessions_by_ephemeral
            .get_mut(&K_J5_VOLUME.0)
            .unwrap()
            .setting = excluding;
        // Tests read default settings, which have no such rule.
        engine.manager.reload_settings();
        assert!(engine.state().scan_active, "the scan goes on");
        engine.serve_scan(None);
        let state = engine.state();
        assert!(state.reconcile_failed && !state.journal_opening);
        let mut guard = engine.manager.state.lock();
        let session = guard.sessions_by_ephemeral.get_mut(&K_J5_VOLUME.0).unwrap();
        assert_eq!(session.retry.phase, RetryPhase::Immediate);
        assert!(!session.rules_changed, "asked for only once");
        drop(guard);
        engine.pipeline.close();
    }

    /// The rules may change while there is no session, or the service or the engine may stop before
    /// the scan with the new ones is complete.
    #[test]
    fn rules_other_than_the_scanned_ones_lead_to_a_full_scan() {
        for finished in [false, true] {
            let dir = tempfile::tempdir().expect("tempdir");
            let db = dir.path().join("rules.db");
            let engine = J5Engine::open(&db);
            // The scan that this one goes on from had an exclusion.
            assert!(
                engine
                    .pipeline
                    .set_scanned_rules(engine.row, "-Z:\\Other\n")
            );
            engine
                .pipeline
                .apply_mft_batch_v2(engine.row, &j5_present()[0]);
            if finished {
                assert!(engine.pipeline.mark_scan_complete(engine.row));
            } else {
                assert!(engine.pipeline.set_scan_cursor(engine.row, &[1]));
            }
            engine.connect();
            assert!(engine.state().scan_active && engine.state().reconciling);
            assert!(engine.session_cursor().is_empty(), "from the start");
            engine.serve_scan(Some(1));
            engine.pipeline.close();

            // An unfinished scan settles nothing.
            let next = J5Engine::open(&db);
            next.connect();
            assert!(next.state().scan_active && next.state().reconciling);
            next.serve_scan(None);
            next.pipeline.close();

            let last = J5Engine::open(&db);
            last.connect();
            assert!(!last.state().scan_active && last.state().scan_complete);
            last.pipeline.close();
        }
    }

    /// The scan that a folder move asks for waits a while after the last one, and is still made if
    /// the engine stops before it.
    #[test]
    fn a_requested_scan_waits_and_outlives_the_engine() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("asked.db");
        let engine = J5Engine::open(&db);
        assert!(
            engine
                .pipeline
                .apply_mft_batch_v2(engine.row, &j5_present().concat())
        );
        assert!(engine.pipeline.mark_scan_complete(engine.row));
        let rules = scan_rules_text(&VolumeSetting::for_drive(&[], 'Z'));
        assert!(engine.pipeline.set_scanned_rules(engine.row, &rules));
        engine.connect();
        assert!(!engine.state().scan_active);
        {
            let mut guard = engine.manager.state.lock();
            let session = guard.sessions_by_ephemeral.get_mut(&K_J5_VOLUME.0);
            let session = session.expect("session");
            session.last_reconciliation_time = 10_000;
            session.reconcile_now = true;
            assert!(!session.requested_reconciliation_is_due(10_001));
            let due = 10_000 + K_REQUESTED_RECONCILIATION_INTERVAL_SECS;
            assert!(session.requested_reconciliation_is_due(due));
            session.reconcile_now = false;
            assert!(!session.requested_reconciliation_is_due(due));

            // Any scan answers the request.
            session.reconcile_now = true;
            engine.pipeline.request_rescan_for_testing(engine.row);
            session.begin_reconciliation_pass(&engine.pipeline);
            assert!(!session.reconcile_now);
            assert!(!engine.pipeline.take_rescan_request(engine.row));
        }
        engine.pipeline.request_rescan_for_testing(engine.row);
        engine.pipeline.close();

        let next = J5Engine::open(&db);
        next.connect();
        assert!(next.state().scan_active && next.state().reconciling);
        next.serve_scan(None);
        next.pipeline.close();
        let last = J5Engine::open(&db);
        last.connect();
        assert!(!last.state().scan_active);
        last.pipeline.close();
    }

    /// Going back to the scanned rules does not bring back what the others removed meanwhile.
    #[test]
    fn rules_changed_back_and_forth_lead_to_a_full_scan() {
        let scanned = VolumeSetting::for_drive(&[], 'Z');
        let mut excluding = scanned.clone();
        excluding.rules.push(ff_protocol::settings::DirectoryRule {
            path: "Z:\\Other".to_owned(),
            include: false,
        });
        let mut off = scanned.clone();
        off.enabled = false;
        for other in [excluding, off] {
            let dir = tempfile::tempdir().expect("tempdir");
            let db = dir.path().join("rules.db");
            let engine = J5Engine::open(&db);
            engine.connect();
            engine.serve_scan(None);
            engine.pipeline.set_volume_rules(engine.row, other);
            assert!(
                engine
                    .pipeline
                    .apply_mft_batch_v2(engine.row, &j5_present()[0])
            );
            engine
                .pipeline
                .set_volume_rules(engine.row, scanned.clone());
            engine.pipeline.close();

            let next = J5Engine::open(&db);
            next.connect();
            assert!(next.state().scan_active && next.state().reconciling);
            next.pipeline.close();
        }
    }

    #[test]
    fn a_rule_edit_during_a_pause_leads_to_a_full_scan_on_resume() {
        for finished in [false, true] {
            let dir = tempfile::tempdir().expect("tempdir");
            let engine = J5Engine::open(&dir.path().join("rules.db"));
            engine.connect();
            engine.serve_scan((!finished).then_some(1));
            engine.manager.set_paused(true);
            engine
                .manager
                .state
                .lock()
                .sessions_by_ephemeral
                .get_mut(&K_J5_VOLUME.0)
                .unwrap()
                .setting
                .rules = vec![ff_protocol::settings::DirectoryRule {
                path: "Z:\\Other".to_owned(),
                include: false,
            }];
            engine.manager.reload_settings();
            assert!(!engine.state().scan_active, "still paused");
            engine.manager.set_paused(false);
            let state = engine.state();
            assert!(state.scan_active && state.reconciling, "{finished}");
            assert!(engine.session_cursor().is_empty(), "from the start");
            engine.serve_scan(None);
            assert!(engine.state().scan_complete && !engine.state().reconcile_failed);
            engine.pipeline.close();
        }
    }

    /// The crawler may start its own pass on the volume while the service scans it. Finishing the
    /// scan must not end that pass, which has not seen the files yet.
    #[test]
    fn e12_scan_end_does_not_finish_the_pass_of_a_crawl() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = J5Engine::open(&tmp.path().join("e12.db"));
        engine.connect();
        engine.serve_scan(None);
        let rows = || {
            let metadata = engine.pipeline.get_volume_metadata(engine.row);
            metadata.unwrap().entry_count
        };
        let before = rows();
        assert!(before > 0);

        assert!(engine.manager.request_reconciliation(b'Z' as u16));
        engine.manager.on_scan_attempt_started(K_J5_VOLUME);
        for (index, batch) in j5_present().into_iter().enumerate() {
            engine
                .manager
                .on_scan_batch_v2(K_J5_VOLUME, vec![index as u8 + 1], batch);
        }
        let crawl_pass = engine.pipeline.begin_crawl_reconciliation_pass(engine.row);
        engine.manager.on_scan_complete(K_J5_VOLUME);

        assert_eq!(rows(), before);
        assert!(engine.pipeline.is_reconciliation_pass_active(engine.row));
        assert!(engine.state().reconcile_failed, "the scan is repeated");
        engine
            .pipeline
            .abort_crawl_reconciliation_pass(engine.row, crawl_pass);
    }

    #[test]
    fn e5_new_drive_is_asked_for_and_leaves_running_scans_alone() {
        let now = Instant::now();
        let mut state = ManagerState::new();
        state.listed_drive_mask = 0b100;
        assert!(!state.is_relist_due(0b100, now));
        assert!(
            !state.is_relist_due(0b1100, now),
            "the drive may not be ready"
        );
        assert!(state.is_relist_due(0b1100, now + K_RELIST_DELAY));
        assert!(!state.is_relist_due(0b1100, now + K_RELIST_DELAY * 2));

        let tmp = tempfile::tempdir().unwrap();
        let engine = J5Engine::open(&tmp.path().join("e5.db"));
        assert!(engine.manager.serves_drive(b'Q' as u16), "not known yet");
        engine.connect();
        assert!(engine.manager.serves_drive(b'Z' as u16));
        assert!(!engine.manager.serves_drive(b'Q' as u16));
        engine.serve_scan(Some(1));
        let cursor = engine.session_cursor();
        assert!(!cursor.is_empty());
        engine.connect();
        // The scan was neither restarted nor made to wait for a new start marker.
        assert_eq!(engine.manager.state.lock().scan_attempt_seq, 1);
        assert!(engine.state().scan_active);
        assert_eq!(engine.session_cursor(), cursor);
    }

    #[test]
    fn e11_drives_stay_visible_when_only_the_service_stops() {
        let letter = ascii_upper_u16(u16::from(
            std::env::temp_dir().to_string_lossy().as_bytes()[0],
        ));
        let real = resolve_volume_key_for_drive_letter(letter).unwrap();
        for (key, letter, stays) in [(real, letter, true), (j5_key(), b'Z' as u16, false)] {
            let tmp = tempfile::tempdir().unwrap();
            let engine = J5Engine::open(&tmp.path().join("e11.db"));
            let id = VolumeId(9);
            engine.manager.inject_volume_list_for_testing(
                vec![VolumeInfo {
                    id,
                    drive_letter: letter,
                }],
                key,
            );
            let row = engine.pipeline.resolve_volume(&key);
            let available = || engine.pipeline.get_volume_metadata(row).unwrap().available;
            assert!(available());
            engine
                .manager
                .on_connection_state_change(ConnectionState::Disconnected, UnavailableReason::None);
            assert_eq!(available(), stays);
        }
    }
}
