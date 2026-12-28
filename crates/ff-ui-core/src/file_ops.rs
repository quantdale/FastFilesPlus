//! Pure file operation policies, conflict planning, undo/redo reconciliation,
//! and two-phase atomic batch-rename planning & rollback (`FileOperationPolicy.h/.cpp`,
//! `BatchRenameDialog.h/.cpp`, `FileOperations.cpp`).

use std::collections::{BTreeMap, BTreeSet};

use ff_protocol::windows_path::{case_insensitive_path_less, windows_path_equal};

pub const K_HRESULT_ERROR_CANCELLED: i32 = -2_147_023_673; // HRESULT_FROM_WIN32(ERROR_CANCELLED = 1223) = 0x800704C7
pub const K_COPYENGINE_E_USER_CANCELLED: i32 = -2_144_927_744; // 0x80270000

#[must_use]
pub const fn is_requested_cancellation_failure(error: i32, requested: bool) -> bool {
    requested && (error == K_HRESULT_ERROR_CANCELLED || error == K_COPYENGINE_E_USER_CANCELLED)
}

fn split_parent_and_name(path: &str) -> (&str, &str) {
    let trimmed = path.trim_end_matches(['\\', '/']);
    match trimmed.rfind(['\\', '/']) {
        Some(pos) => {
            let parent = if pos == 2 && trimmed.as_bytes().get(1) == Some(&b':') {
                &trimmed[..=pos]
            } else {
                &trimmed[..pos]
            };
            (parent, &trimmed[pos + 1..])
        }
        None => ("", trimmed),
    }
}

fn split_stem_and_ext(file_name: &str) -> (&str, &str) {
    match file_name.rfind('.') {
        Some(dot) if dot > 0 => (&file_name[..dot], &file_name[dot..]),
        _ => (file_name, ""),
    }
}

fn join_windows_path(folder: &str, name: &str) -> String {
    if folder.is_empty() {
        return name.to_owned();
    }
    if folder.ends_with('\\') || folder.ends_with('/') {
        format!("{folder}{name}")
    } else {
        format!("{folder}\\{name}")
    }
}

fn lexically_normal_windows(path: &str) -> String {
    let replaced = path.replace('/', "\\");
    let has_extended = replaced.starts_with("\\\\?\\");
    let is_unc = !has_extended && replaced.starts_with("\\\\");
    let bytes = replaced.as_bytes();
    let drive_prefix = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some(&replaced[..2])
    } else {
        None
    };

    let mut stack: Vec<&str> = Vec::new();
    let rest = if let Some(after_unc) = replaced.strip_prefix("\\\\?\\UNC\\") {
        after_unc
    } else if let Some(after_ext) = replaced.strip_prefix("\\\\?\\") {
        after_ext
    } else if is_unc {
        &replaced[2..]
    } else if let Some(d) = drive_prefix {
        &replaced[d.len()..]
    } else {
        &replaced[..]
    };

    let rooted = rest.starts_with('\\');
    for part in rest.split('\\') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            if let Some(&last) = stack.last()
                && last != ".."
            {
                stack.pop();
                continue;
            }
            if !rooted {
                stack.push("..");
            }
        } else {
            stack.push(part);
        }
    }

    let mut out = String::new();
    if replaced.starts_with("\\\\?\\UNC\\") {
        out.push_str("\\\\?\\UNC\\");
    } else if has_extended {
        out.push_str("\\\\?\\");
    } else if is_unc {
        out.push_str("\\\\");
    } else if let Some(d) = drive_prefix {
        out.push_str(d);
        if rooted {
            out.push('\\');
        }
    } else if rooted {
        out.push('\\');
    }

    for (i, part) in stack.iter().enumerate() {
        if i > 0 && !out.ends_with('\\') {
            out.push('\\');
        }
        out.push_str(part);
    }
    out
}

fn destination_key(path: &str) -> String {
    lexically_normal_windows(path)
}

fn normalize_transfer_path(path: &str) -> String {
    let mut value = destination_key(path);
    if value.len() >= 8 && windows_path_equal(&value[..8], "\\\\?\\UNC\\") {
        value = format!("\\\\{}", &value[8..]);
    } else if let Some(rest) = value.strip_prefix("\\\\?\\") {
        value = rest.to_owned();
    }
    value = value.replace('/', "\\");
    while value.ends_with('\\') {
        value.pop();
    }
    value
}

fn path_contains(parent: &str, child: &str) -> bool {
    if child.len() < parent.len() {
        return false;
    }
    if !windows_path_equal(parent, &child[..parent.len()]) {
        return false;
    }
    child.len() == parent.len() || child.as_bytes()[parent.len()] == b'\\'
}

#[must_use]
pub fn transfer_paths_overlap(left: &str, right: &str) -> bool {
    let a = normalize_transfer_path(left);
    let b = normalize_transfer_path(right);
    if a.is_empty() || b.is_empty() {
        return true;
    }
    path_contains(&a, &b) || path_contains(&b, &a)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConflictChoice {
    Replace,
    Skip,
    KeepBoth,
    #[default]
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ConflictDecision {
    pub choice: ConflictChoice,
    pub apply_to_all_remaining: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TransferPlanItem {
    pub source: String,
    pub destination_name: String,
    pub replaces_existing: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReversibleOperationKind {
    Rename,
    Move,
    RecycleDelete,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReversiblePath {
    pub original_path: String,
    pub resulting_path: String,
    pub shell_item_id: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReplacementTarget {
    pub source: String,
    pub destination: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplacementSafety {
    Safe,
    Overlap,
    Incomplete,
}

#[must_use]
pub fn evaluate_replacement_safety(
    submitted_ordinary: usize,
    ordinary_failed: bool,
    ordinary_results: &[ReversiblePath],
    replacements: &[ReplacementTarget],
) -> ReplacementSafety {
    if ordinary_failed
        || ordinary_results.len() != submitted_ordinary
        || ordinary_results.iter().any(|r| r.resulting_path.is_empty())
        || replacements.iter().any(|r| r.destination.is_empty())
    {
        return ReplacementSafety::Incomplete;
    }

    let mut ordinary_paths = Vec::with_capacity(ordinary_results.len());
    for result in ordinary_results {
        let p = normalize_transfer_path(&result.resulting_path);
        if p.is_empty() {
            return ReplacementSafety::Incomplete;
        }
        ordinary_paths.push(p);
    }

    let mut replacement_paths = Vec::with_capacity(replacements.len());
    for replacement in replacements {
        let p = normalize_transfer_path(&replacement.destination);
        if p.is_empty() {
            return ReplacementSafety::Incomplete;
        }
        replacement_paths.push(p);
    }

    ordinary_paths.sort_by(|a, b| {
        if case_insensitive_path_less(a, b) {
            std::cmp::Ordering::Less
        } else if windows_path_equal(a, b) {
            std::cmp::Ordering::Equal
        } else {
            std::cmp::Ordering::Greater
        }
    });

    for target in &replacement_paths {
        if ordinary_paths.iter().any(|o| windows_path_equal(o, target)) {
            return ReplacementSafety::Overlap;
        }
        for o in &ordinary_paths {
            if path_contains(target, o) || path_contains(o, target) {
                return ReplacementSafety::Overlap;
            }
        }
    }

    ReplacementSafety::Safe
}

pub fn is_valid_file_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("A name is required.");
    }
    if name.encode_utf16().count() > 255 {
        return Err("A Windows filename component cannot exceed 255 characters.");
    }
    if name == "." || name == ".." {
        return Err("That name is reserved by Windows.");
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err("A name cannot end with a period or space.");
    }
    for ch in name.chars() {
        if (ch as u32) < 32 || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            return Err("The name contains a character Windows does not allow.");
        }
    }
    let stem_upper = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    if matches!(
        stem_upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        return Err("That name is reserved by Windows.");
    }
    Ok(())
}

#[must_use]
pub fn generate_keep_both_name<F>(
    destination_folder: &str,
    original_name: &str,
    mut exists: F,
) -> String
where
    F: FnMut(&str) -> bool,
{
    let (raw_stem, ext) = split_stem_and_ext(original_name);
    let stem = if raw_stem.is_empty() {
        original_name
    } else {
        raw_stem
    };
    for suffix in 2..1_000_000u32 {
        let candidate = format!("{stem} ({suffix}){ext}");
        let full = join_windows_path(destination_folder, &candidate);
        if !exists(&full) {
            return candidate;
        }
    }
    String::new()
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct CaseInsensitiveKey(String);

impl Ord for CaseInsensitiveKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        if windows_path_equal(&self.0, &other.0) {
            std::cmp::Ordering::Equal
        } else if case_insensitive_path_less(&self.0, &other.0) {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Greater
        }
    }
}

impl PartialOrd for CaseInsensitiveKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[must_use]
pub fn build_transfer_plan<E, P>(
    sources: &[String],
    destination_folder: &str,
    mut exists: E,
    mut prompt: P,
) -> Option<Vec<TransferPlanItem>>
where
    E: FnMut(&str) -> bool,
    P: FnMut(&str, &str) -> ConflictDecision,
{
    let mut result = Vec::new();
    let mut planned: BTreeSet<CaseInsensitiveKey> = BTreeSet::new();
    let mut remaining_choice: Option<ConflictChoice> = None;

    for source in sources {
        let (_, original_name) = split_parent_and_name(source);
        let destination_path = join_windows_path(destination_folder, original_name);
        let key = CaseInsensitiveKey(destination_key(&destination_path));
        let planned_collision = planned.contains(&key);
        let external_collision = exists(&destination_path);

        if !planned_collision && !external_collision {
            result.push(TransferPlanItem {
                source: source.clone(),
                destination_name: String::new(),
                replaces_existing: false,
            });
            planned.insert(key);
            continue;
        }

        let choice = if let Some(c) = remaining_choice {
            c
        } else {
            let decision = prompt(source, &destination_path);
            if decision.apply_to_all_remaining && decision.choice != ConflictChoice::Cancel {
                remaining_choice = Some(decision.choice);
            }
            decision.choice
        };

        match choice {
            ConflictChoice::Cancel => return None,
            ConflictChoice::Skip => continue,
            ConflictChoice::Replace if !planned_collision => {
                result.push(TransferPlanItem {
                    source: source.clone(),
                    destination_name: String::new(),
                    replaces_existing: true,
                });
                planned.insert(key);
            }
            ConflictChoice::Replace | ConflictChoice::KeepBoth => {
                let new_name = generate_keep_both_name(destination_folder, original_name, |p| {
                    planned.contains(&CaseInsensitiveKey(destination_key(p))) || exists(p)
                });
                if new_name.is_empty() {
                    return None;
                }
                let reserved = join_windows_path(destination_folder, &new_name);
                result.push(TransferPlanItem {
                    source: source.clone(),
                    destination_name: new_name,
                    replaces_existing: false,
                });
                planned.insert(CaseInsensitiveKey(destination_key(&reserved)));
            }
        }
    }

    Some(result)
}

#[must_use]
pub fn build_link_plan<E>(
    sources: &[String],
    destination_folder: &str,
    mut exists: E,
) -> Vec<TransferPlanItem>
where
    E: FnMut(&str) -> bool,
{
    let mut result = Vec::with_capacity(sources.len());
    let mut planned: BTreeSet<CaseInsensitiveKey> = BTreeSet::new();

    for source in sources {
        let (_, leaf) = split_parent_and_name(source);
        let base_name = format!("{leaf}.lnk");
        let candidate_full = join_windows_path(destination_folder, &base_name);
        let occupied = planned.contains(&CaseInsensitiveKey(destination_key(&candidate_full)))
            || exists(&candidate_full);
        let name = if occupied {
            let n = generate_keep_both_name(destination_folder, &base_name, |p| {
                planned.contains(&CaseInsensitiveKey(destination_key(p))) || exists(p)
            });
            if n.is_empty() {
                break;
            }
            n
        } else {
            base_name
        };
        let reserved = join_windows_path(destination_folder, &name);
        planned.insert(CaseInsensitiveKey(destination_key(&reserved)));
        result.push(TransferPlanItem {
            source: source.clone(),
            destination_name: name,
            replaces_existing: false,
        });
    }
    result
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RestorePlanItem {
    pub restore_index: usize,
    pub destination_name: String,
    pub replaces_existing: bool,
}

#[must_use]
pub fn build_restore_plan<E, P>(
    paths: &[ReversiblePath],
    mut exists: E,
    mut prompt: P,
) -> Option<Vec<RestorePlanItem>>
where
    E: FnMut(&str) -> bool,
    P: FnMut(&str, &str) -> ConflictDecision,
{
    let mut result = Vec::new();
    let mut planned: BTreeSet<CaseInsensitiveKey> = BTreeSet::new();
    let mut remaining_choice: Option<ConflictChoice> = None;

    for (index, item) in paths.iter().enumerate() {
        let original_path = &item.original_path;
        let (folder, orig_name) = split_parent_and_name(original_path);
        let key = CaseInsensitiveKey(destination_key(original_path));
        let planned_collision = planned.contains(&key);

        if !planned_collision && !exists(original_path) {
            result.push(RestorePlanItem {
                restore_index: index,
                destination_name: String::new(),
                replaces_existing: false,
            });
            planned.insert(key);
            continue;
        }

        let choice = if let Some(c) = remaining_choice {
            c
        } else {
            let decision = prompt(original_path, original_path);
            if decision.apply_to_all_remaining && decision.choice != ConflictChoice::Cancel {
                remaining_choice = Some(decision.choice);
            }
            decision.choice
        };

        match choice {
            ConflictChoice::Cancel => return None,
            ConflictChoice::Skip => continue,
            ConflictChoice::Replace if !planned_collision => {
                result.push(RestorePlanItem {
                    restore_index: index,
                    destination_name: String::new(),
                    replaces_existing: true,
                });
                planned.insert(key);
            }
            ConflictChoice::Replace | ConflictChoice::KeepBoth => {
                let name = generate_keep_both_name(folder, orig_name, |p| {
                    planned.contains(&CaseInsensitiveKey(destination_key(p))) || exists(p)
                });
                if name.is_empty() {
                    return None;
                }
                let reserved = join_windows_path(folder, &name);
                result.push(RestorePlanItem {
                    restore_index: index,
                    destination_name: name,
                    replaces_existing: false,
                });
                planned.insert(CaseInsensitiveKey(destination_key(&reserved)));
            }
        }
    }

    Some(result)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReversibleOperation {
    pub kind: ReversibleOperationKind,
    pub paths: Vec<ReversiblePath>,
}

#[derive(Debug, Clone, Default)]
pub struct OperationHistory {
    entries: Vec<ReversibleOperation>,
}

impl OperationHistory {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_rename(&mut self, original_path: String, resulting_path: String) {
        self.entries.push(ReversibleOperation {
            kind: ReversibleOperationKind::Rename,
            paths: vec![ReversiblePath {
                original_path,
                resulting_path,
                shell_item_id: Vec::new(),
            }],
        });
    }

    pub fn push_move(&mut self, paths: Vec<ReversiblePath>) {
        if !paths.is_empty() {
            self.entries.push(ReversibleOperation {
                kind: ReversibleOperationKind::Move,
                paths,
            });
        }
    }

    pub fn push_recycle_delete(&mut self, paths: Vec<ReversiblePath>) {
        if !paths.is_empty() {
            self.entries.push(ReversibleOperation {
                kind: ReversibleOperationKind::RecycleDelete,
                paths,
            });
        }
    }

    pub fn push(&mut self, operation: ReversibleOperation) {
        if !operation.paths.is_empty() {
            self.entries.push(operation);
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn pop(&mut self) -> Option<ReversibleOperation> {
        self.entries.pop()
    }

    #[must_use]
    pub fn peek(&self) -> Option<&ReversibleOperation> {
        self.entries.last()
    }

    #[must_use]
    pub fn entries(&self) -> &[ReversibleOperation] {
        &self.entries
    }
}

/// Terminal per-root outcome produced by an undo or redo execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryItemOutcome {
    /// Item was skipped, cancelled before mutation, or failed before changing the
    /// filesystem; keep it retryable on the originating stack.
    Retryable,
    /// Item completed on disk with confirmed resulting destination and/or recycle ID.
    Committed {
        resulting_path: String,
        shell_item_id: Vec<u8>,
        replaced_existing: bool,
    },
    /// Item modified the filesystem in a way that cannot be safely reversed.
    Irreversible { reason: String },
}

/// Associates a `HistoryItemOutcome` with the index of a root in the pending
/// `ReversibleOperation::paths` vector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRootOutcome {
    pub root_index: usize,
    pub outcome: HistoryItemOutcome,
}

/// Summary of how a terminal undo/redo event updated the history stacks.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HistoryReconcileResult {
    pub consumed: bool,
    pub committed_inverse_count: usize,
    pub retryable_count: usize,
    pub irreversible_count: usize,
    pub irreversible_paths: Vec<String>,
}

/// Pure undo/redo stack reconciliation state matching `WindowShell`.
#[derive(Debug, Clone, Default)]
pub struct UndoRedoReconciler {
    pub undo: OperationHistory,
    pub redo: OperationHistory,
    pending_undos: BTreeMap<u64, ReversibleOperation>,
    pending_redos: BTreeMap<u64, ReversibleOperation>,
    reconciled_normal_ops: BTreeSet<u64>,
    next_token: u64,
}

impl UndoRedoReconciler {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    #[must_use]
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    #[must_use]
    pub fn pending_token_count(&self) -> usize {
        self.pending_undos.len() + self.pending_redos.len()
    }

    pub fn record_completed_normal(&mut self, operation: ReversibleOperation) {
        self.redo = OperationHistory::new();
        self.undo.push(operation);
    }

    /// Records a completed normal operation at most once per non-zero `operation_id`.
    /// Returns `true` when the operation advanced history, `false` on duplicate delivery.
    pub fn record_completed_normal_with_id(
        &mut self,
        operation_id: u64,
        operation: ReversibleOperation,
    ) -> bool {
        if operation_id != 0 && !self.reconciled_normal_ops.insert(operation_id) {
            return false;
        }
        self.record_completed_normal(operation);
        true
    }

    fn alloc_token(&mut self) -> u64 {
        self.next_token = self.next_token.wrapping_add(1);
        if self.next_token == 0 {
            self.next_token = 1;
        }
        self.next_token
    }

    pub fn begin_undo(&mut self) -> Option<(u64, ReversibleOperation)> {
        let op = self.undo.pop()?;
        let token = self.alloc_token();
        self.pending_undos.insert(token, op.clone());
        Some((token, op))
    }

    pub fn begin_redo(&mut self) -> Option<(u64, ReversibleOperation)> {
        let op = self.redo.pop()?;
        let token = self.alloc_token();
        self.pending_redos.insert(token, op.clone());
        Some((token, op))
    }

    /// Reconciles an outstanding undo or redo token using per-root terminal outcomes.
    ///
    /// Consumes each token at most once. Skipped/unperformed items stay retryable on
    /// the originating stack, confirmed reversible changes move to the opposite stack
    /// using their actual destinations and fresh recycle identifiers, and any
    /// replacement or ambiguous completion is omitted from both stacks and reported
    /// as irreversible.
    pub fn reconcile_terminal_outcomes(
        &mut self,
        token: u64,
        cancelled: bool,
        outcomes: &[HistoryRootOutcome],
    ) -> HistoryReconcileResult {
        let (is_undo, op) = if let Some(op) = self.pending_undos.remove(&token) {
            (true, op)
        } else if let Some(op) = self.pending_redos.remove(&token) {
            (false, op)
        } else {
            return HistoryReconcileResult::default();
        };

        let root_count = op.paths.len();
        let mut slot_outcomes: Vec<Option<HistoryItemOutcome>> = vec![None; root_count];
        let mut ambiguous_slots: Vec<bool> = vec![false; root_count];
        for entry in outcomes {
            if entry.root_index < root_count {
                if slot_outcomes[entry.root_index].is_some() {
                    ambiguous_slots[entry.root_index] = true;
                } else {
                    slot_outcomes[entry.root_index] = Some(entry.outcome.clone());
                }
            }
        }

        let mut inverse_paths: Vec<ReversiblePath> = Vec::new();
        let mut retryable_paths: Vec<ReversiblePath> = Vec::new();
        let mut irreversible_paths: Vec<String> = Vec::new();

        for (idx, orig) in op.paths.iter().enumerate() {
            let display_path = if !orig.original_path.is_empty() {
                orig.original_path.clone()
            } else {
                orig.resulting_path.clone()
            };

            if ambiguous_slots[idx] {
                irreversible_paths.push(display_path);
                continue;
            }

            let resolved = match slot_outcomes[idx].take() {
                Some(outcome) => outcome,
                None if cancelled && outcomes.is_empty() => HistoryItemOutcome::Retryable,
                None => HistoryItemOutcome::Irreversible {
                    reason: "Missing completion evidence".to_owned(),
                },
            };

            match resolved {
                HistoryItemOutcome::Retryable => {
                    retryable_paths.push(orig.clone());
                }
                HistoryItemOutcome::Irreversible { .. } => {
                    irreversible_paths.push(display_path);
                }
                HistoryItemOutcome::Committed {
                    resulting_path,
                    shell_item_id,
                    replaced_existing,
                } => {
                    if replaced_existing {
                        irreversible_paths.push(if !resulting_path.is_empty() {
                            resulting_path
                        } else {
                            display_path
                        });
                        continue;
                    }

                    let built_inverse = match (is_undo, op.kind) {
                        (true, ReversibleOperationKind::Rename | ReversibleOperationKind::Move) => {
                            if resulting_path.is_empty() || orig.resulting_path.is_empty() {
                                None
                            } else {
                                Some(ReversiblePath {
                                    original_path: resulting_path,
                                    resulting_path: orig.resulting_path.clone(),
                                    shell_item_id: Vec::new(),
                                })
                            }
                        }
                        (
                            false,
                            ReversibleOperationKind::Rename | ReversibleOperationKind::Move,
                        ) => {
                            if resulting_path.is_empty() || orig.original_path.is_empty() {
                                None
                            } else {
                                Some(ReversiblePath {
                                    original_path: orig.original_path.clone(),
                                    resulting_path,
                                    shell_item_id: Vec::new(),
                                })
                            }
                        }
                        (true, ReversibleOperationKind::RecycleDelete) => {
                            if resulting_path.is_empty() {
                                None
                            } else {
                                Some(ReversiblePath {
                                    original_path: resulting_path,
                                    resulting_path: String::new(),
                                    shell_item_id: Vec::new(),
                                })
                            }
                        }
                        (false, ReversibleOperationKind::RecycleDelete) => {
                            if shell_item_id.is_empty() || orig.original_path.is_empty() {
                                None
                            } else {
                                Some(ReversiblePath {
                                    original_path: orig.original_path.clone(),
                                    resulting_path: String::new(),
                                    shell_item_id,
                                })
                            }
                        }
                    };

                    if let Some(inv) = built_inverse {
                        inverse_paths.push(inv);
                    } else {
                        irreversible_paths.push(display_path);
                    }
                }
            }
        }

        let committed_inverse_count = inverse_paths.len();
        let retryable_count = retryable_paths.len();
        let irreversible_count = irreversible_paths.len();

        if !retryable_paths.is_empty() {
            let retry_op = ReversibleOperation {
                kind: op.kind,
                paths: retryable_paths,
            };
            if is_undo {
                self.undo.push(retry_op);
            } else {
                self.redo.push(retry_op);
            }
        }
        if !inverse_paths.is_empty() {
            let inv_op = ReversibleOperation {
                kind: op.kind,
                paths: inverse_paths,
            };
            if is_undo {
                self.redo.push(inv_op);
            } else {
                self.undo.push(inv_op);
            }
        }

        HistoryReconcileResult {
            consumed: true,
            committed_inverse_count,
            retryable_count,
            irreversible_count,
            irreversible_paths,
        }
    }

    /// Reconciles an outstanding undo or redo token on terminal completion using
    /// whole-operation success semantics (legacy helper; prefer
    /// `reconcile_terminal_outcomes`).
    pub fn reconcile_terminal(&mut self, token: u64, completed_without_failures: bool) -> bool {
        let (is_undo, paths_len, op_snapshot) = if let Some(op) = self.pending_undos.get(&token) {
            (true, op.paths.len(), Some(op.clone()))
        } else if let Some(op) = self.pending_redos.get(&token) {
            (false, op.paths.len(), Some(op.clone()))
        } else {
            return false;
        };
        let Some(op) = op_snapshot else {
            return false;
        };
        let outcomes: Vec<HistoryRootOutcome> = (0..paths_len)
            .map(|idx| {
                let item = &op.paths[idx];
                let outcome = if !completed_without_failures {
                    HistoryItemOutcome::Retryable
                } else {
                    match (is_undo, op.kind) {
                        (true, ReversibleOperationKind::Rename | ReversibleOperationKind::Move) => {
                            HistoryItemOutcome::Committed {
                                resulting_path: item.original_path.clone(),
                                shell_item_id: Vec::new(),
                                replaced_existing: false,
                            }
                        }
                        (
                            false,
                            ReversibleOperationKind::Rename | ReversibleOperationKind::Move,
                        ) => HistoryItemOutcome::Committed {
                            resulting_path: item.resulting_path.clone(),
                            shell_item_id: Vec::new(),
                            replaced_existing: false,
                        },
                        (true, ReversibleOperationKind::RecycleDelete) => {
                            HistoryItemOutcome::Committed {
                                resulting_path: item.original_path.clone(),
                                shell_item_id: Vec::new(),
                                replaced_existing: false,
                            }
                        }
                        (false, ReversibleOperationKind::RecycleDelete) => {
                            HistoryItemOutcome::Committed {
                                resulting_path: String::new(),
                                shell_item_id: item.shell_item_id.clone(),
                                replaced_existing: false,
                            }
                        }
                    }
                };
                HistoryRootOutcome {
                    root_index: idx,
                    outcome,
                }
            })
            .collect();
        self.reconcile_terminal_outcomes(token, false, &outcomes)
            .consumed
    }
}

// ---------------------------------------------------------------------------
// BatchRenamePlanner + Two-Phase Staging & Rollback
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BatchRenameCase {
    #[default]
    Unchanged,
    Lowercase,
    Uppercase,
    TitleCase,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchRenameOptions {
    pub find_text: String,
    pub replace_text: String,
    pub use_regex: bool,
    pub case_sensitive: bool,
    pub prefix: String,
    pub suffix: String,
    pub add_counter: bool,
    pub start_number: i32,
    pub step_number: i32,
    pub zero_pad: i32,
    pub case_transform: BatchRenameCase,
    pub new_extension: String,
}

impl Default for BatchRenameOptions {
    fn default() -> Self {
        Self {
            find_text: String::new(),
            replace_text: String::new(),
            use_regex: false,
            case_sensitive: false,
            prefix: String::new(),
            suffix: String::new(),
            add_counter: false,
            start_number: 1,
            step_number: 1,
            zero_pad: 3,
            case_transform: BatchRenameCase::Unchanged,
            new_extension: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BatchRenameEntry {
    pub source_path: String,
    pub original_name: String,
    pub proposed_name: String,
    pub changed: bool,
    pub has_error: bool,
    pub error_reason: String,
}

fn to_title_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut start_word = true;
    for ch in s.chars() {
        if ch.is_alphanumeric() {
            if start_word {
                for up in ch.to_uppercase() {
                    out.push(up);
                }
            } else {
                for lo in ch.to_lowercase() {
                    out.push(lo);
                }
            }
            start_word = false;
        } else {
            out.push(ch);
            start_word = true;
        }
    }
    out
}

fn replace_all_literal(input: &str, find: &str, replace: &str, case_sensitive: bool) -> String {
    if find.is_empty() {
        return input.to_owned();
    }
    if case_sensitive {
        return input.replace(find, replace);
    }
    // Ordinal ASCII/Unicode lowercase scan matching character boundaries.
    let hay_chars: Vec<char> = input.chars().collect();
    let needle_lower: Vec<char> = find.chars().flat_map(char::to_lowercase).collect();
    if needle_lower.is_empty() {
        return input.to_owned();
    }
    let hay_lower: Vec<Vec<char>> = hay_chars
        .iter()
        .map(|c| c.to_lowercase().collect())
        .collect();
    let mut out = String::new();
    let mut i = 0usize;
    while i < hay_chars.len() {
        // Attempt match starting at hay_chars[i]
        let mut matched_end = None;
        let mut ni = 0usize;
        let mut hi = i;
        while ni < needle_lower.len() && hi < hay_lower.len() {
            let folded = &hay_lower[hi];
            if ni + folded.len() > needle_lower.len() {
                break;
            }
            if folded
                .iter()
                .enumerate()
                .all(|(k, &fc)| fc == needle_lower[ni + k])
            {
                ni += folded.len();
                hi += 1;
            } else {
                break;
            }
        }
        if ni == needle_lower.len() {
            matched_end = Some(hi);
        }
        if let Some(end) = matched_end {
            out.push_str(replace);
            i = end;
        } else {
            out.push(hay_chars[i]);
            i += 1;
        }
    }
    out
}

fn pad_number(value: i32, width: i32) -> String {
    let negative = value < 0;
    let abs_val = (i64::from(value)).unsigned_abs();
    let mut s = abs_val.to_string();
    let w = width.max(0) as usize;
    if s.len() < w {
        let zeros = "0".repeat(w - s.len());
        s.insert_str(0, &zeros);
    }
    if negative {
        s.insert(0, '-');
    }
    s
}

// ---------------------------------------------------------------------------
// Compact pure-Rust bounded regex engine for BatchRenamePlanner
// ---------------------------------------------------------------------------

mod mini_regex {
    #[derive(Clone, Debug)]
    pub(super) enum ClassItem {
        Single(char),
        Range(char, char),
        Digit,
        Word,
        Space,
        NonDigit,
        NonWord,
        NonSpace,
    }

    #[derive(Clone, Debug)]
    pub(super) enum Atom {
        Any,
        Char(char),
        Class {
            negated: bool,
            items: Vec<ClassItem>,
        },
        Group(usize, Vec<Vec<Node>>),
        NonCapturing(Vec<Vec<Node>>),
        AnchorStart,
        AnchorEnd,
    }

    #[derive(Clone, Debug)]
    pub(super) struct Node {
        pub(super) atom: Atom,
        pub(super) min: usize,
        pub(super) max: Option<usize>,
        pub(super) greedy: bool,
    }

    pub(super) struct CompiledRegex {
        branches: Vec<Vec<Node>>,
        group_count: usize,
        case_sensitive: bool,
    }

    struct Parser<'a> {
        chars: &'a [char],
        pos: usize,
        group_count: usize,
    }

    impl<'a> Parser<'a> {
        fn parse(pattern: &str, case_sensitive: bool) -> Result<CompiledRegex, ()> {
            let chars: Vec<char> = pattern.chars().collect();
            let mut p = Parser {
                chars: &chars,
                pos: 0,
                group_count: 0,
            };
            let branches = p.parse_alternation(false)?;
            if p.pos != p.chars.len() {
                return Err(());
            }
            Ok(CompiledRegex {
                branches,
                group_count: p.group_count,
                case_sensitive,
            })
        }

        fn peek(&self) -> Option<char> {
            self.chars.get(self.pos).copied()
        }

        fn next(&mut self) -> Option<char> {
            let ch = self.chars.get(self.pos).copied()?;
            self.pos += 1;
            Some(ch)
        }

        fn parse_alternation(&mut self, in_group: bool) -> Result<Vec<Vec<Node>>, ()> {
            let mut branches = Vec::new();
            branches.push(self.parse_sequence(in_group)?);
            while self.peek() == Some('|') {
                self.next();
                branches.push(self.parse_sequence(in_group)?);
            }
            Ok(branches)
        }

        fn parse_sequence(&mut self, in_group: bool) -> Result<Vec<Node>, ()> {
            let mut nodes = Vec::new();
            while let Some(ch) = self.peek() {
                if ch == '|' || (in_group && ch == ')') {
                    break;
                }
                if ch == ')' && !in_group {
                    return Err(());
                }
                let atom = self.parse_atom()?;
                let (min, max, greedy) = self.parse_quantifier(&atom)?;
                nodes.push(Node {
                    atom,
                    min,
                    max,
                    greedy,
                });
            }
            Ok(nodes)
        }

        fn parse_atom(&mut self) -> Result<Atom, ()> {
            let ch = self.next().ok_or(())?;
            match ch {
                '.' => Ok(Atom::Any),
                '^' => Ok(Atom::AnchorStart),
                '$' => Ok(Atom::AnchorEnd),
                '*' | '+' | '?' | '{' => Err(()),
                '(' => {
                    if self.chars.get(self.pos..self.pos + 2) == Some(&['?', ':']) {
                        self.pos += 2;
                        let inner = self.parse_alternation(true)?;
                        if self.next() != Some(')') {
                            return Err(());
                        }
                        Ok(Atom::NonCapturing(inner))
                    } else {
                        self.group_count += 1;
                        let idx = self.group_count;
                        let inner = self.parse_alternation(true)?;
                        if self.next() != Some(')') {
                            return Err(());
                        }
                        Ok(Atom::Group(idx, inner))
                    }
                }
                '[' => self.parse_class(),
                '\\' => {
                    let esc = self.next().ok_or(())?;
                    match esc {
                        'd' => Ok(Atom::Class {
                            negated: false,
                            items: vec![ClassItem::Digit],
                        }),
                        'D' => Ok(Atom::Class {
                            negated: false,
                            items: vec![ClassItem::NonDigit],
                        }),
                        'w' => Ok(Atom::Class {
                            negated: false,
                            items: vec![ClassItem::Word],
                        }),
                        'W' => Ok(Atom::Class {
                            negated: false,
                            items: vec![ClassItem::NonWord],
                        }),
                        's' => Ok(Atom::Class {
                            negated: false,
                            items: vec![ClassItem::Space],
                        }),
                        'S' => Ok(Atom::Class {
                            negated: false,
                            items: vec![ClassItem::NonSpace],
                        }),
                        'n' => Ok(Atom::Char('\n')),
                        'r' => Ok(Atom::Char('\r')),
                        't' => Ok(Atom::Char('\t')),
                        other => Ok(Atom::Char(other)),
                    }
                }
                other => Ok(Atom::Char(other)),
            }
        }

        fn parse_class(&mut self) -> Result<Atom, ()> {
            let mut negated = false;
            if self.peek() == Some('^') {
                self.next();
                negated = true;
            }
            let mut items = Vec::new();
            let mut first = true;
            loop {
                let ch = self.next().ok_or(())?;
                if ch == ']' && !first {
                    break;
                }
                first = false;
                let item_char = if ch == '\\' {
                    let esc = self.next().ok_or(())?;
                    match esc {
                        'd' => {
                            items.push(ClassItem::Digit);
                            continue;
                        }
                        'D' => {
                            items.push(ClassItem::NonDigit);
                            continue;
                        }
                        'w' => {
                            items.push(ClassItem::Word);
                            continue;
                        }
                        'W' => {
                            items.push(ClassItem::NonWord);
                            continue;
                        }
                        's' => {
                            items.push(ClassItem::Space);
                            continue;
                        }
                        'S' => {
                            items.push(ClassItem::NonSpace);
                            continue;
                        }
                        'n' => '\n',
                        'r' => '\r',
                        't' => '\t',
                        other => other,
                    }
                } else {
                    ch
                };

                if self.peek() == Some('-') && self.chars.get(self.pos + 1).copied() != Some(']') {
                    self.next(); // consume '-'
                    let end_ch = self.next().ok_or(())?;
                    let end_val = if end_ch == '\\' {
                        self.next().ok_or(())?
                    } else {
                        end_ch
                    };
                    if item_char > end_val {
                        return Err(());
                    }
                    items.push(ClassItem::Range(item_char, end_val));
                } else {
                    items.push(ClassItem::Single(item_char));
                }
            }
            Ok(Atom::Class { negated, items })
        }

        fn parse_quantifier(&mut self, atom: &Atom) -> Result<(usize, Option<usize>, bool), ()> {
            if matches!(atom, Atom::AnchorStart | Atom::AnchorEnd) {
                return Ok((1, Some(1), true));
            }
            let (min, max) = match self.peek() {
                Some('*') => {
                    self.next();
                    (0, None)
                }
                Some('+') => {
                    self.next();
                    (1, None)
                }
                Some('?') => {
                    self.next();
                    (0, Some(1))
                }
                Some('{') => {
                    self.next();
                    let min = self.parse_uint()?;
                    let max = if self.peek() == Some(',') {
                        self.next();
                        if self.peek() == Some('}') {
                            None
                        } else {
                            let m = self.parse_uint()?;
                            if m < min {
                                return Err(());
                            }
                            Some(m)
                        }
                    } else {
                        Some(min)
                    };
                    if self.next() != Some('}') {
                        return Err(());
                    }
                    (min, max)
                }
                _ => return Ok((1, Some(1), true)),
            };
            let greedy = if self.peek() == Some('?') {
                self.next();
                false
            } else {
                true
            };
            Ok((min, max, greedy))
        }

        fn parse_uint(&mut self) -> Result<usize, ()> {
            let mut val = 0usize;
            let mut any = false;
            while let Some(c) = self.peek() {
                if let Some(d) = c.to_digit(10) {
                    any = true;
                    val = val
                        .checked_mul(10)
                        .and_then(|v| v.checked_add(d as usize))
                        .ok_or(())?;
                    self.next();
                } else {
                    break;
                }
            }
            if any { Ok(val) } else { Err(()) }
        }
    }

    impl CompiledRegex {
        pub(super) fn compile(pattern: &str, case_sensitive: bool) -> Result<Self, ()> {
            Parser::parse(pattern, case_sensitive)
        }

        pub(super) fn replace_all(&self, input: &str, replacement: &str) -> String {
            let chars: Vec<char> = input.chars().collect();
            let mut out = String::new();
            let mut pos = 0usize;
            let mut last_match_end: Option<usize> = None;

            while pos <= chars.len() {
                let mut caps = vec![None; self.group_count + 1];
                let mut budget = 100_000usize;
                if let Some(end) =
                    self.match_branches(&self.branches, &chars, pos, &mut caps, &mut budget)
                {
                    if Some(end) == last_match_end && end == pos {
                        if pos < chars.len() {
                            out.push(chars[pos]);
                        }
                        pos += 1;
                        continue;
                    }
                    let full_match: String = chars[pos..end].iter().collect();
                    let expanded = expand_replacement(replacement, &full_match, &chars, &caps);
                    out.push_str(&expanded);
                    last_match_end = Some(end);
                    if end == pos {
                        if pos < chars.len() {
                            out.push(chars[pos]);
                        }
                        pos += 1;
                    } else {
                        pos = end;
                    }
                } else {
                    if pos < chars.len() {
                        out.push(chars[pos]);
                    }
                    pos += 1;
                }
            }
            out
        }

        fn char_eq(&self, a: char, b: char) -> bool {
            if self.case_sensitive {
                a == b
            } else {
                a.to_lowercase().eq(b.to_lowercase())
            }
        }

        fn class_item_matches(&self, item: &ClassItem, ch: char) -> bool {
            match item {
                ClassItem::Single(c) => self.char_eq(ch, *c),
                ClassItem::Range(lo, hi) => {
                    if self.case_sensitive {
                        ch >= *lo && ch <= *hi
                    } else {
                        let cl = ch.to_lowercase().next().unwrap_or(ch);
                        let ll = lo.to_lowercase().next().unwrap_or(*lo);
                        let hl = hi.to_lowercase().next().unwrap_or(*hi);
                        (ch >= *lo && ch <= *hi) || (cl >= ll && cl <= hl)
                    }
                }
                ClassItem::Digit => ch.is_ascii_digit(),
                ClassItem::NonDigit => !ch.is_ascii_digit(),
                ClassItem::Word => ch.is_alphanumeric() || ch == '_',
                ClassItem::NonWord => !(ch.is_alphanumeric() || ch == '_'),
                ClassItem::Space => ch.is_whitespace(),
                ClassItem::NonSpace => !ch.is_whitespace(),
            }
        }

        fn match_branches(
            &self,
            branches: &[Vec<Node>],
            chars: &[char],
            pos: usize,
            caps: &mut Vec<Option<(usize, usize)>>,
            budget: &mut usize,
        ) -> Option<usize> {
            for branch in branches {
                let saved = caps.clone();
                if let Some(end) = self.match_seq(branch, chars, pos, caps, budget) {
                    return Some(end);
                }
                *caps = saved;
            }
            None
        }

        fn match_seq(
            &self,
            nodes: &[Node],
            chars: &[char],
            pos: usize,
            caps: &mut Vec<Option<(usize, usize)>>,
            budget: &mut usize,
        ) -> Option<usize> {
            if *budget == 0 {
                return None;
            }
            *budget -= 1;
            let Some((first, rest)) = nodes.split_first() else {
                return Some(pos);
            };
            self.match_quantified(first, rest, chars, pos, 0, caps, budget)
        }

        #[allow(clippy::too_many_arguments)]
        fn match_quantified(
            &self,
            node: &Node,
            rest: &[Node],
            chars: &[char],
            pos: usize,
            count: usize,
            caps: &mut Vec<Option<(usize, usize)>>,
            budget: &mut usize,
        ) -> Option<usize> {
            if *budget == 0 {
                return None;
            }
            *budget -= 1;

            let can_take_more = node.max.is_none_or(|m| count < m);
            let must_take_more = count < node.min;

            if !node.greedy && !must_take_more {
                let saved = caps.clone();
                if let Some(end) = self.match_seq(rest, chars, pos, caps, budget) {
                    return Some(end);
                }
                *caps = saved;
            }

            if can_take_more {
                let saved = caps.clone();
                if let Some(next_pos) = self.match_atom(&node.atom, chars, pos, caps, budget)
                    && !(next_pos == pos && count >= node.min && node.max.is_none())
                    && let Some(end) =
                        self.match_quantified(node, rest, chars, next_pos, count + 1, caps, budget)
                {
                    return Some(end);
                }
                *caps = saved;
            }

            if node.greedy && !must_take_more {
                let saved = caps.clone();
                if let Some(end) = self.match_seq(rest, chars, pos, caps, budget) {
                    return Some(end);
                }
                *caps = saved;
            }

            None
        }

        fn match_atom(
            &self,
            atom: &Atom,
            chars: &[char],
            pos: usize,
            caps: &mut Vec<Option<(usize, usize)>>,
            budget: &mut usize,
        ) -> Option<usize> {
            match atom {
                Atom::AnchorStart => (pos == 0).then_some(pos),
                Atom::AnchorEnd => (pos == chars.len()).then_some(pos),
                Atom::Any => (pos < chars.len() && chars[pos] != '\n').then_some(pos + 1),
                Atom::Char(c) => {
                    (pos < chars.len() && self.char_eq(chars[pos], *c)).then_some(pos + 1)
                }
                Atom::Class { negated, items } => {
                    if pos >= chars.len() {
                        return None;
                    }
                    let ch = chars[pos];
                    let hit = items.iter().any(|it| self.class_item_matches(it, ch));
                    if hit != *negated { Some(pos + 1) } else { None }
                }
                Atom::Group(idx, branches) => {
                    let end = self.match_branches(branches, chars, pos, caps, budget)?;
                    if *idx < caps.len() {
                        caps[*idx] = Some((pos, end));
                    }
                    Some(end)
                }
                Atom::NonCapturing(branches) => {
                    self.match_branches(branches, chars, pos, caps, budget)
                }
            }
        }
    }

    fn expand_replacement(
        replacement: &str,
        full_match: &str,
        chars: &[char],
        caps: &[Option<(usize, usize)>],
    ) -> String {
        let mut out = String::new();
        let bytes: Vec<char> = replacement.chars().collect();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == '$' && i + 1 < bytes.len() {
                match bytes[i + 1] {
                    '$' => {
                        out.push('$');
                        i += 2;
                        continue;
                    }
                    '&' => {
                        out.push_str(full_match);
                        i += 2;
                        continue;
                    }
                    d if d.is_ascii_digit() => {
                        let idx = d.to_digit(10).unwrap_or(0) as usize;
                        if idx == 0 {
                            out.push_str(full_match);
                        } else if let Some(Some((s, e))) = caps.get(idx) {
                            for ch in &chars[*s..*e] {
                                out.push(*ch);
                            }
                        }
                        i += 2;
                        continue;
                    }
                    _ => {}
                }
            }
            out.push(bytes[i]);
            i += 1;
        }
        out
    }
}

#[must_use]
pub fn compute_batch_rename_plan<D, E>(
    source_paths: &[String],
    options: &BatchRenameOptions,
    mut is_directory: D,
    mut path_exists: E,
) -> Vec<BatchRenameEntry>
where
    D: FnMut(&str) -> bool,
    E: FnMut(&str) -> bool,
{
    let mut entries = Vec::with_capacity(source_paths.len());
    let mut source_keys: BTreeSet<CaseInsensitiveKey> = BTreeSet::new();
    for src in source_paths {
        source_keys.insert(CaseInsensitiveKey(lexically_normal_windows(src)));
    }

    let compiled_regex = if options.use_regex && !options.find_text.is_empty() {
        mini_regex::CompiledRegex::compile(&options.find_text, options.case_sensitive).ok()
    } else {
        None
    };
    let regex_valid =
        !(options.use_regex && !options.find_text.is_empty() && compiled_regex.is_none());

    let mut counter = options.start_number;
    let step = if options.step_number == 0 {
        1
    } else {
        options.step_number
    };
    let mut target_counts: BTreeMap<CaseInsensitiveKey, Vec<usize>> = BTreeMap::new();

    for (i, source_path) in source_paths.iter().enumerate() {
        let (parent_dir, original_name) = split_parent_and_name(source_path);
        let is_dir = is_directory(source_path);
        let (raw_stem, raw_ext) = if is_dir {
            (original_name, "")
        } else {
            split_stem_and_ext(original_name)
        };

        if !regex_valid {
            entries.push(BatchRenameEntry {
                source_path: source_path.clone(),
                original_name: original_name.to_owned(),
                proposed_name: original_name.to_owned(),
                changed: false,
                has_error: true,
                error_reason: "Invalid regex pattern".to_owned(),
            });
            continue;
        }

        let mut stem = raw_stem.to_owned();
        if !options.find_text.is_empty() {
            if let Some(re) = &compiled_regex {
                stem = re.replace_all(&stem, &options.replace_text);
            } else {
                stem = replace_all_literal(
                    &stem,
                    &options.find_text,
                    &options.replace_text,
                    options.case_sensitive,
                );
            }
        }

        stem = format!("{}{stem}{}", options.prefix, options.suffix);
        if options.add_counter {
            if !stem.is_empty() {
                stem.push('_');
            }
            stem.push_str(&pad_number(counter, options.zero_pad));
            counter = counter.saturating_add(step);
        }

        stem = match options.case_transform {
            BatchRenameCase::Lowercase => stem.to_lowercase(),
            BatchRenameCase::Uppercase => stem.to_uppercase(),
            BatchRenameCase::TitleCase => to_title_case(&stem),
            BatchRenameCase::Unchanged => stem,
        };

        let ext = if !is_dir && !options.new_extension.is_empty() {
            if options.new_extension.starts_with('.') {
                options.new_extension.clone()
            } else {
                format!(".{}", options.new_extension)
            }
        } else {
            raw_ext.to_owned()
        };

        let proposed_name = format!("{stem}{ext}");
        let changed = proposed_name != original_name;
        let mut has_error = false;
        let mut error_reason = String::new();

        if let Err(reason) = is_valid_file_name(&proposed_name) {
            has_error = true;
            error_reason = reason.to_owned();
        }

        let target_path = join_windows_path(parent_dir, &proposed_name);
        let target_key = CaseInsensitiveKey(lexically_normal_windows(&target_path));
        target_counts.entry(target_key.clone()).or_default().push(i);

        if !has_error && changed && !source_keys.contains(&target_key) && path_exists(&target_path)
        {
            has_error = true;
            error_reason = "Name already exists".to_owned();
        }

        entries.push(BatchRenameEntry {
            source_path: source_path.clone(),
            original_name: original_name.to_owned(),
            proposed_name,
            changed,
            has_error,
            error_reason,
        });
    }

    for indices in target_counts.values() {
        if indices.len() > 1 {
            for &idx in indices {
                entries[idx].has_error = true;
                entries[idx].error_reason = "Duplicate target name".to_owned();
            }
        }
    }

    entries
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchRenameStageItem {
    pub source_path: String,
    pub staging_path: String,
    pub target_path: String,
    pub new_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameStep {
    pub from: String,
    pub to: String,
}

#[must_use]
pub fn batch_rename_staging_name(pid: u32, seq: u64) -> String {
    format!(".ff_batch_{pid}_{seq}.tmp")
}

/// Pure two-phase planner generating deterministic `.ff_batch_<pid>_<seq>.tmp`
/// staging paths for all changed, error-free entries.
#[must_use]
pub fn plan_two_phase_batch_rename<E>(
    entries: &[BatchRenameEntry],
    pid: u32,
    start_seq: u64,
    mut path_exists: E,
) -> Option<Vec<BatchRenameStageItem>>
where
    E: FnMut(&str) -> bool,
{
    if entries.iter().any(|e| e.has_error) {
        return None;
    }
    let mut seq = start_seq;
    let mut plan = Vec::new();
    let mut reserved_staging: BTreeSet<CaseInsensitiveKey> = BTreeSet::new();

    for entry in entries {
        if !entry.changed {
            continue;
        }
        let (parent, _) = split_parent_and_name(&entry.source_path);
        let target_path = join_windows_path(parent, &entry.proposed_name);

        let mut chosen_staging = None;
        for _ in 0..64 {
            let candidate = join_windows_path(parent, &batch_rename_staging_name(pid, seq));
            seq = seq.wrapping_add(1);
            let key = CaseInsensitiveKey(lexically_normal_windows(&candidate));
            if !reserved_staging.contains(&key) && !path_exists(&candidate) {
                reserved_staging.insert(key);
                chosen_staging = Some(candidate);
                break;
            }
        }
        let staging_path = chosen_staging?;
        plan.push(BatchRenameStageItem {
            source_path: entry.source_path.clone(),
            staging_path,
            target_path,
            new_name: entry.proposed_name.clone(),
        });
    }

    Some(plan)
}

/// Computes the exact swap-safe rollback sequence when Phase 2 fails after
/// `committed_count` items succeeded (`target -> staging` for committed items,
/// then `staging -> source` for all staged items in reverse order).
#[must_use]
pub fn build_phase2_rollback_steps(
    staged: &[BatchRenameStageItem],
    committed_count: usize,
) -> Vec<RenameStep> {
    let committed = committed_count.min(staged.len());
    let mut steps = Vec::with_capacity(committed + staged.len());

    // First temporarily return committed targets back to their staging names so
    // any chain/swap target (e.g. A->B, B->A) is freed before restoring sources.
    for item in staged[..committed].iter().rev() {
        steps.push(RenameStep {
            from: item.target_path.clone(),
            to: item.staging_path.clone(),
        });
    }

    // Restore every staged item back to its original path in reverse order.
    for item in staged.iter().rev() {
        steps.push(RenameStep {
            from: item.staging_path.clone(),
            to: item.source_path.clone(),
        });
    }

    steps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filename_validation_and_transfer_plans() {
        assert!(is_valid_file_name("report.pdf").is_ok());
        assert!(is_valid_file_name("CON.txt").is_err());
        assert!(is_valid_file_name("bad.").is_err());
        assert!(is_valid_file_name("bad ").is_err());
        assert!(is_valid_file_name("a<b").is_err());
        assert!(is_valid_file_name(&"a".repeat(256)).is_err());

        // Intra-batch collision forces KeepBoth even when prompt returns Replace.
        let sources = vec![r"C:\SrcA\dup.txt".to_owned(), r"C:\SrcB\dup.txt".to_owned()];
        let plan = build_transfer_plan(
            &sources,
            r"C:\Dst",
            |_| false,
            |_, _| ConflictDecision {
                choice: ConflictChoice::Replace,
                apply_to_all_remaining: false,
            },
        )
        .unwrap();
        assert_eq!(plan.len(), 2);
        assert!(!plan[0].replaces_existing);
        assert_eq!(plan[1].destination_name, "dup (2).txt");
        assert!(!plan[1].replaces_existing);

        assert_eq!(
            evaluate_replacement_safety(
                1,
                false,
                &[ReversiblePath {
                    original_path: r"C:\A\x.txt".to_owned(),
                    resulting_path: r"C:\Dst\x.txt".to_owned(),
                    shell_item_id: vec![],
                }],
                &[ReplacementTarget {
                    source: r"C:\B\x.txt".to_owned(),
                    destination: r"C:\Dst\x.txt".to_owned(),
                }],
            ),
            ReplacementSafety::Overlap
        );
    }

    #[test]
    fn batch_rename_regex_and_two_phase_swap_rollback() {
        let sources = vec![r"C:\Dir\A.txt".to_owned(), r"C:\Dir\B.txt".to_owned()];
        let mut opts = BatchRenameOptions {
            use_regex: true,
            find_text: "^(.+)$".to_owned(),
            replace_text: "$1_new".to_owned(),
            ..Default::default()
        };
        let plan = compute_batch_rename_plan(&sources, &opts, |_| false, |_| false);
        assert_eq!(plan[0].proposed_name, "A_new.txt");
        assert_eq!(plan[1].proposed_name, "B_new.txt");
        assert!(!plan[0].has_error);

        // Invalid regex flags all entries.
        opts.find_text = "[unclosed".to_owned();
        let bad_plan = compute_batch_rename_plan(&sources, &opts, |_| false, |_| false);
        assert!(bad_plan.iter().all(|e| e.has_error));

        // Swap A -> B, B -> A two-phase staging & rollback.
        let swap_entries = vec![
            BatchRenameEntry {
                source_path: r"C:\Dir\A.txt".to_owned(),
                original_name: "A.txt".to_owned(),
                proposed_name: "B.txt".to_owned(),
                changed: true,
                has_error: false,
                error_reason: String::new(),
            },
            BatchRenameEntry {
                source_path: r"C:\Dir\B.txt".to_owned(),
                original_name: "B.txt".to_owned(),
                proposed_name: "A.txt".to_owned(),
                changed: true,
                has_error: false,
                error_reason: String::new(),
            },
        ];
        let staged = plan_two_phase_batch_rename(&swap_entries, 42, 1, |_| false).unwrap();
        assert_eq!(staged.len(), 2);
        assert!(staged[0].staging_path.ends_with(".ff_batch_42_1.tmp"));
        let rollback = build_phase2_rollback_steps(&staged, 1);
        assert_eq!(rollback.len(), 3);
        assert_eq!(rollback[0].from, r"C:\Dir\B.txt");
        assert_eq!(rollback[0].to, staged[0].staging_path);
    }

    #[test]
    fn undo_redo_reconciler_restores_on_failure() {
        let mut rec = UndoRedoReconciler::new();
        rec.record_completed_normal(ReversibleOperation {
            kind: ReversibleOperationKind::Rename,
            paths: vec![ReversiblePath {
                original_path: r"C:\a.txt".to_owned(),
                resulting_path: r"C:\b.txt".to_owned(),
                shell_item_id: vec![],
            }],
        });
        let (tok, _) = rec.begin_undo().unwrap();
        assert!(rec.undo.is_empty());
        assert!(rec.reconcile_terminal(tok, false));
        assert_eq!(rec.undo.len(), 1);
        assert!(rec.redo.is_empty());

        assert!(rec.can_undo());
        assert!(!rec.can_redo());
        let (tok2, _) = rec.begin_undo().unwrap();
        assert!(rec.reconcile_terminal(tok2, true));
        assert!(rec.undo.is_empty());
        assert_eq!(rec.redo.len(), 1);
        assert!(!rec.can_undo());
        assert!(rec.can_redo());

        // Redo failure restores back onto redo stack.
        let (rtok1, _) = rec.begin_redo().unwrap();
        assert!(!rec.can_redo());
        assert!(rec.reconcile_terminal(rtok1, false));
        assert!(rec.can_redo());
        assert!(!rec.can_undo());

        // Redo success moves back onto undo stack.
        let (rtok2, _) = rec.begin_redo().unwrap();
        assert!(rec.reconcile_terminal(rtok2, true));
        assert!(rec.can_undo());
        assert!(!rec.can_redo());
    }

    #[test]
    fn reconciler_all_skip_partial_batch_keep_both_repeated_recycle_and_duplicate_tokens() {
        // 1. All restores skipped: undo stays intact, redo stays empty, conflicting file safe.
        let mut rec = UndoRedoReconciler::new();
        rec.record_completed_normal(ReversibleOperation {
            kind: ReversibleOperationKind::RecycleDelete,
            paths: vec![ReversiblePath {
                original_path: r"C:\Work\doc.txt".to_owned(),
                resulting_path: String::new(),
                shell_item_id: vec![1, 2, 3, 4],
            }],
        });
        let (tok_skip, _) = rec.begin_undo().unwrap();
        let res_skip = rec.reconcile_terminal_outcomes(
            tok_skip,
            false,
            &[HistoryRootOutcome {
                root_index: 0,
                outcome: HistoryItemOutcome::Retryable,
            }],
        );
        assert!(res_skip.consumed);
        assert_eq!(res_skip.retryable_count, 1);
        assert_eq!(res_skip.committed_inverse_count, 0);
        assert_eq!(res_skip.irreversible_count, 0);
        assert!(rec.can_undo());
        assert!(!rec.can_redo());
        assert_eq!(
            rec.undo.peek().unwrap().paths[0].shell_item_id,
            vec![1, 2, 3, 4]
        );

        // Duplicate terminal notification for the same token is ignored.
        let dup_res = rec.reconcile_terminal_outcomes(
            tok_skip,
            false,
            &[HistoryRootOutcome {
                root_index: 0,
                outcome: HistoryItemOutcome::Committed {
                    resulting_path: r"C:\Work\doc.txt".to_owned(),
                    shell_item_id: vec![],
                    replaced_existing: false,
                },
            }],
        );
        assert!(!dup_res.consumed);
        assert!(rec.can_undo());
        assert!(!rec.can_redo());

        // 2. Keep Both + repeated recycling refreshes actual destination and PIDL.
        let (tok_kb, _) = rec.begin_undo().unwrap();
        let res_kb = rec.reconcile_terminal_outcomes(
            tok_kb,
            false,
            &[HistoryRootOutcome {
                root_index: 0,
                outcome: HistoryItemOutcome::Committed {
                    resulting_path: r"C:\Work\doc (2).txt".to_owned(),
                    shell_item_id: vec![],
                    replaced_existing: false,
                },
            }],
        );
        assert!(res_kb.consumed);
        assert_eq!(res_kb.committed_inverse_count, 1);
        assert!(!rec.can_undo());
        assert!(rec.can_redo());
        assert_eq!(
            rec.redo.peek().unwrap().paths[0].original_path,
            r"C:\Work\doc (2).txt"
        );

        // Redo recycles `doc (2).txt` and produces a brand-new PIDL [9, 8, 7, 6].
        let (tok_redo_rec, redo_op) = rec.begin_redo().unwrap();
        assert_eq!(redo_op.paths[0].original_path, r"C:\Work\doc (2).txt");
        let res_redo_rec = rec.reconcile_terminal_outcomes(
            tok_redo_rec,
            false,
            &[HistoryRootOutcome {
                root_index: 0,
                outcome: HistoryItemOutcome::Committed {
                    resulting_path: String::new(),
                    shell_item_id: vec![9, 8, 7, 6],
                    replaced_existing: false,
                },
            }],
        );
        assert!(res_redo_rec.consumed);
        assert!(rec.can_undo());
        assert!(!rec.can_redo());
        let refreshed = &rec.undo.peek().unwrap().paths[0];
        assert_eq!(refreshed.original_path, r"C:\Work\doc (2).txt");
        assert_eq!(refreshed.shell_item_id, vec![9, 8, 7, 6]);

        // 3. Partial batch of two moves: first commits (with Keep Both), second skipped/fails.
        let mut rec_batch = UndoRedoReconciler::new();
        rec_batch.record_completed_normal(ReversibleOperation {
            kind: ReversibleOperationKind::Move,
            paths: vec![
                ReversiblePath {
                    original_path: r"C:\Src\first.txt".to_owned(),
                    resulting_path: r"C:\Dst\first.txt".to_owned(),
                    shell_item_id: vec![],
                },
                ReversiblePath {
                    original_path: r"C:\Src\second.txt".to_owned(),
                    resulting_path: r"C:\Dst\second.txt".to_owned(),
                    shell_item_id: vec![],
                },
            ],
        });
        let (tok_partial, _) = rec_batch.begin_undo().unwrap();
        let res_partial = rec_batch.reconcile_terminal_outcomes(
            tok_partial,
            false,
            &[
                HistoryRootOutcome {
                    root_index: 0,
                    outcome: HistoryItemOutcome::Committed {
                        resulting_path: r"C:\Src\first (2).txt".to_owned(),
                        shell_item_id: vec![],
                        replaced_existing: false,
                    },
                },
                HistoryRootOutcome {
                    root_index: 1,
                    outcome: HistoryItemOutcome::Retryable,
                },
            ],
        );
        assert!(res_partial.consumed);
        assert_eq!(res_partial.committed_inverse_count, 1);
        assert_eq!(res_partial.retryable_count, 1);
        assert_eq!(res_partial.irreversible_count, 0);
        // Redo has only first (using its actual Keep Both path); undo retains second.
        let redo_paths = &rec_batch.redo.peek().unwrap().paths;
        assert_eq!(redo_paths.len(), 1);
        assert_eq!(redo_paths[0].original_path, r"C:\Src\first (2).txt");
        assert_eq!(redo_paths[0].resulting_path, r"C:\Dst\first.txt");
        let undo_paths = &rec_batch.undo.peek().unwrap().paths;
        assert_eq!(undo_paths.len(), 1);
        assert_eq!(undo_paths[0].original_path, r"C:\Src\second.txt");
        assert_eq!(undo_paths[0].resulting_path, r"C:\Dst\second.txt");

        // 4. Replacement or missing PIDL produces an irreversible outcome omitted from both stacks.
        let mut rec_irrev = UndoRedoReconciler::new();
        rec_irrev.record_completed_normal(ReversibleOperation {
            kind: ReversibleOperationKind::Move,
            paths: vec![ReversiblePath {
                original_path: r"C:\Src\rep.txt".to_owned(),
                resulting_path: r"C:\Dst\rep.txt".to_owned(),
                shell_item_id: vec![],
            }],
        });
        let (tok_rep, _) = rec_irrev.begin_undo().unwrap();
        let res_rep = rec_irrev.reconcile_terminal_outcomes(
            tok_rep,
            false,
            &[HistoryRootOutcome {
                root_index: 0,
                outcome: HistoryItemOutcome::Committed {
                    resulting_path: r"C:\Src\rep.txt".to_owned(),
                    shell_item_id: vec![],
                    replaced_existing: true,
                },
            }],
        );
        assert!(res_rep.consumed);
        assert_eq!(res_rep.committed_inverse_count, 0);
        assert_eq!(res_rep.retryable_count, 0);
        assert_eq!(res_rep.irreversible_count, 1);
        assert_eq!(
            res_rep.irreversible_paths,
            vec![r"C:\Src\rep.txt".to_owned()]
        );
        assert!(!rec_irrev.can_undo());
        assert!(!rec_irrev.can_redo());
        assert_eq!(rec_irrev.pending_token_count(), 0);

        // 5. Idempotent normal-operation reconciliation by operation_id (O2) and
        //    non-retryable blocked rollback suppression (O3).
        let mut rec_idem = UndoRedoReconciler::new();
        let op = ReversibleOperation {
            kind: ReversibleOperationKind::Rename,
            paths: vec![ReversiblePath {
                original_path: r"C:\Dir\a.txt".to_owned(),
                resulting_path: r"C:\Dir\b.txt".to_owned(),
                shell_item_id: vec![],
            }],
        };
        assert!(rec_idem.record_completed_normal_with_id(42, op.clone()));
        assert!(!rec_idem.record_completed_normal_with_id(42, op.clone()));
        assert!(!rec_idem.record_completed_normal_with_id(42, op));
        assert_eq!(rec_idem.undo.len(), 1);

        let (tok_blk, _) = rec_idem.begin_undo().unwrap();
        assert_eq!(rec_idem.pending_token_count(), 1);
        let blk_res = rec_idem.reconcile_terminal_outcomes(
            tok_blk,
            true,
            &[HistoryRootOutcome {
                root_index: 0,
                outcome: HistoryItemOutcome::Irreversible {
                    reason: r"Rollback blocked; file remains at C:\Dir\.ff_batch_1_1.tmp"
                        .to_owned(),
                },
            }],
        );
        assert!(blk_res.consumed);
        assert_eq!(blk_res.retryable_count, 0);
        assert_eq!(blk_res.irreversible_count, 1);
        assert_eq!(rec_idem.pending_token_count(), 0);
        assert!(!rec_idem.can_undo());
        assert!(!rec_idem.can_redo());
    }
}
