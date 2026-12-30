//! Search scopes, match-tier classification, relevance & allocated-size sorting,
//! bounded top-N `SearchAccumulator` (`admit_view`), and path reconstruction.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use crate::needle::{
    AsciiFoldNeedle, compare_ordinal, compare_ordinal_u16_str, ordinal_equal, ordinal_equal_u16,
    ordinal_starts_with, ordinal_starts_with_u16,
};
use crate::path::same_volume;
use crate::query::{Candidate, CandidateView, MatchDiagnostics, Query};

const K_MAX_FOLDER_NOISE_PENALTY: i32 = 1;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SearchScope {
    CurrentFolder = 0,
    CurrentFolderAndSubfolders = 1,
    CurrentDrive = 2,
    #[default]
    AllIndexedLocations = 3,
}

impl SearchScope {
    #[must_use]
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::CurrentFolder),
            1 => Some(Self::CurrentFolderAndSubfolders),
            2 => Some(Self::CurrentDrive),
            3 => Some(Self::AllIndexedLocations),
            _ => None,
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum MatchTier {
    Exact = 0,
    Prefix = 1,
    WordBoundary = 2,
    #[default]
    Substring = 3,
    PathOnly = 4,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SortField {
    #[default]
    Relevance = 0,
    Name = 1,
    Path = 2,
    Size = 3,
    Modified = 4,
    Created = 5,
    AllocatedSize = 6,
}

impl SortField {
    #[must_use]
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::Relevance),
            1 => Some(Self::Name),
            2 => Some(Self::Path),
            3 => Some(Self::Size),
            4 => Some(Self::Modified),
            5 => Some(Self::Created),
            6 => Some(Self::AllocatedSize),
            _ => None,
        }
    }
}

pub type CandidateFilter = Arc<dyn Fn(&Candidate) -> bool + Send + Sync>;

#[derive(Clone)]
pub struct SearchRequest {
    pub query: Query,
    pub scope: SearchScope,
    pub scope_path: String,
    pub sort_field: SortField,
    pub descending: bool,
    pub chunk_size: usize,
    pub max_results: usize,
    pub persistent_only: bool,
    pub candidate_filter: Option<CandidateFilter>,
    pub candidate_filter_requires_folder: bool,
}

impl Default for SearchRequest {
    fn default() -> Self {
        Self {
            query: Query::default(),
            scope: SearchScope::AllIndexedLocations,
            scope_path: String::new(),
            sort_field: SortField::Relevance,
            descending: false,
            chunk_size: 1024,
            max_results: 0,
            persistent_only: false,
            candidate_filter: None,
            candidate_filter_requires_folder: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchResult {
    pub candidate: Candidate,
    pub tier: MatchTier,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchResponse {
    pub results: Vec<SearchResult>,
    pub cancelled: bool,
    pub truncated: bool,
    pub candidates_visited: usize,
}

#[derive(Debug, Clone, Default)]
pub struct SearchDiagnostics {
    pub match_diag: MatchDiagnostics,
    pub projection_only: bool,
    pub path_needed_decisions: usize,
    pub path_lookups: usize,
    pub matched_rows: usize,
    pub matched_row_handling_ms: f64,
}

fn is_drive_root_with_slash(path: &str) -> bool {
    let b = path.as_bytes();
    if b.len() == 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
    {
        return true;
    }
    b.len() == 7
        && (b.starts_with(br"\\?\") || b.starts_with(b"//?/"))
        && b[4].is_ascii_alphabetic()
        && b[5] == b':'
        && (b[6] == b'\\' || b[6] == b'/')
}

fn trim_scope_trailing_slash(mut path: &str) -> &str {
    while path.len() > 1 && path.ends_with(['\\', '/']) && !is_drive_root_with_slash(path) {
        path = &path[..path.len() - 1];
    }
    path
}

#[must_use]
pub fn is_in_or_under_scope(folder: &str, scope_path: &str) -> bool {
    if scope_path.is_empty() || folder.is_empty() {
        return false;
    }
    let norm_folder = trim_scope_trailing_slash(folder);
    let norm_scope = trim_scope_trailing_slash(scope_path);
    if norm_scope.is_empty() {
        return false;
    }
    if ordinal_equal(norm_folder, norm_scope) {
        return true;
    }
    if !ordinal_starts_with(norm_folder, norm_scope) {
        return false;
    }
    norm_scope.ends_with(['\\', '/'])
        || norm_folder
            .as_bytes()
            .get(norm_scope.len())
            .is_some_and(|&b| b == b'\\' || b == b'/')
}

fn contains_path_segment_sequence(folder: &str, segment: &str) -> bool {
    let fb = folder.as_bytes();
    let sb = segment.as_bytes();
    if fb.len() < sb.len() + 1 {
        return false;
    }
    for pos in 0..=fb.len() - (sb.len() + 1) {
        if fb[pos] != b'\\' && fb[pos] != b'/' {
            continue;
        }
        let start = pos + 1;
        let after = start + sb.len();
        if after < fb.len() && fb[after] != b'\\' && fb[after] != b'/' {
            continue;
        }
        let mut matched = true;
        for i in 0..sb.len() {
            let mut a = fb[start + i];
            let mut b = sb[i];
            if a == b'/' {
                a = b'\\';
            }
            if a.is_ascii_uppercase() {
                a += b'a' - b'A';
            }
            if b.is_ascii_uppercase() {
                b += b'a' - b'A';
            }
            if a != b {
                matched = false;
                break;
            }
        }
        if matched {
            return true;
        }
    }
    false
}

/// Returns a demotion penalty (`1`) for noisy system/build/VCS folder paths, or `0` otherwise.
#[must_use]
pub fn folder_noise_penalty(folder: &str) -> i32 {
    if folder.is_empty() {
        return 0;
    }
    if contains_path_segment_sequence(folder, "WinSxS")
        || contains_path_segment_sequence(folder, "node_modules")
        || contains_path_segment_sequence(folder, ".git")
        || contains_path_segment_sequence(folder, r"AppData\Local\Temp")
        || contains_path_segment_sequence(folder, "$Recycle.Bin")
    {
        K_MAX_FOLDER_NOISE_PENALTY
    } else {
        0
    }
}

const fn is_word_separator_u16(ch: u16) -> bool {
    ch == b' ' as u16
        || ch == b'-' as u16
        || ch == b'_' as u16
        || ch == b'.' as u16
        || ch == b'\\' as u16
        || ch == b'/' as u16
}

fn is_word_boundary_u16(prev: u16, curr: u16) -> bool {
    if is_word_separator_u16(prev) {
        return true;
    }
    let prev_lower = (b'a' as u16..=b'z' as u16).contains(&prev)
        || (prev > 0x7f && char::from_u32(u32::from(prev)).is_some_and(char::is_lowercase));
    let curr_upper = (b'A' as u16..=b'Z' as u16).contains(&curr)
        || (curr > 0x7f && char::from_u32(u32::from(curr)).is_some_and(char::is_uppercase));
    prev_lower && curr_upper
}

const fn is_word_separator_byte(ch: u8) -> bool {
    matches!(ch, b' ' | b'-' | b'_' | b'.' | b'\\' | b'/')
}

const fn is_word_boundary_ascii(prev: u8, curr: u8) -> bool {
    is_word_separator_byte(prev) || (prev.is_ascii_lowercase() && curr.is_ascii_uppercase())
}

/// Evaluates whether `candidate` falls inside the requested [`SearchScope`].
#[must_use]
pub fn in_scope(
    candidate: &Candidate,
    scope: SearchScope,
    root: &str,
    persistent_only: bool,
) -> bool {
    if persistent_only && !candidate.persistent_indexed {
        return false;
    }
    match scope {
        SearchScope::AllIndexedLocations => true,
        SearchScope::CurrentFolder => ordinal_equal(
            trim_scope_trailing_slash(&candidate.folder),
            trim_scope_trailing_slash(root),
        ),
        SearchScope::CurrentDrive => same_volume(root, &candidate.folder),
        SearchScope::CurrentFolderAndSubfolders => {
            let norm_folder = trim_scope_trailing_slash(&candidate.folder);
            let norm_root = trim_scope_trailing_slash(root);
            if ordinal_equal(norm_folder, norm_root) {
                return true;
            }
            if !ordinal_starts_with(norm_folder, norm_root) {
                return false;
            }
            norm_root.is_empty()
                || norm_root.ends_with(['\\', '/'])
                || norm_folder
                    .as_bytes()
                    .get(norm_root.len())
                    .is_some_and(|&b| b == b'\\' || b == b'/')
        }
    }
}

/// Classifies how well `candidate.name` matches `term` (`Exact`, `Prefix`, `WordBoundary`, `Substring`, `PathOnly`).
#[must_use]
pub fn classify_match(candidate: &Candidate, term: &str) -> MatchTier {
    if term.is_empty() {
        return MatchTier::Substring;
    }
    if candidate.name.is_ascii() && term.is_ascii() {
        let nb = candidate.name.as_bytes();
        let tb = term.as_bytes();
        let stem = match candidate.name.rfind('.') {
            Some(dot) => &nb[..dot],
            None => nb,
        };
        if stem.eq_ignore_ascii_case(tb) || nb.eq_ignore_ascii_case(tb) {
            return MatchTier::Exact;
        }
        if nb.len() >= tb.len() && nb[..tb.len()].eq_ignore_ascii_case(tb) {
            return MatchTier::Prefix;
        }
        if tb.len() <= nb.len() {
            let mut found_any = false;
            for pos in 1..=nb.len() - tb.len() {
                if nb[pos..pos + tb.len()].eq_ignore_ascii_case(tb) {
                    if is_word_boundary_ascii(nb[pos - 1], nb[pos]) {
                        return MatchTier::WordBoundary;
                    }
                    found_any = true;
                }
            }
            if found_any {
                return MatchTier::Substring;
            }
        }
        return MatchTier::PathOnly;
    }
    let name_u16: Vec<u16> = candidate.name.encode_utf16().collect();
    let needle = AsciiFoldNeedle::new(term);
    classify_match_view_with_needle(&name_u16, &needle)
}

/// Classifies a pre-materialization UTF-16 `CandidateView` name against `term`.
#[must_use]
pub fn classify_match_view(name: &[u16], term: &str) -> MatchTier {
    if term.is_empty() {
        return MatchTier::Substring;
    }
    let needle = AsciiFoldNeedle::new(term);
    classify_match_view_with_needle(name, &needle)
}

/// [`classify_match_view`] for a caller that classifies many names against one term.
#[must_use]
pub fn classify_match_view_with_needle(name: &[u16], needle: &AsciiFoldNeedle) -> MatchTier {
    let term_u16 = &needle.value_u16;
    if term_u16.is_empty() {
        return MatchTier::Substring;
    }
    let stem = match name.iter().rposition(|&u| u == b'.' as u16) {
        Some(dot) => &name[..dot],
        None => name,
    };
    if ordinal_equal_u16(stem, term_u16) || ordinal_equal_u16(name, term_u16) {
        return MatchTier::Exact;
    }
    if ordinal_starts_with_u16(name, term_u16) {
        return MatchTier::Prefix;
    }
    if term_u16.len() <= name.len() {
        let mut found_any = false;
        if needle.ascii {
            for pos in 1..=name.len() - needle.folded.len() {
                let mut eq = true;
                for i in 0..needle.folded.len() {
                    let mut ch = name[pos + i];
                    if (b'A' as u16..=b'Z' as u16).contains(&ch) {
                        ch += (b'a' - b'A') as u16;
                    }
                    if ch != u16::from(needle.folded[i]) {
                        eq = false;
                        break;
                    }
                }
                if eq {
                    if is_word_boundary_u16(name[pos - 1], name[pos]) {
                        return MatchTier::WordBoundary;
                    }
                    found_any = true;
                }
            }
        } else {
            for pos in 1..=name.len() - term_u16.len() {
                if ordinal_equal_u16(&name[pos..pos + term_u16.len()], term_u16) {
                    if is_word_boundary_u16(name[pos - 1], name[pos]) {
                        return MatchTier::WordBoundary;
                    }
                    found_any = true;
                }
            }
        }
        if found_any {
            return MatchTier::Substring;
        }
    }
    MatchTier::PathOnly
}

fn utf16_len(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.encode_utf16().count()
    }
}

/// Strict weak total-order comparator for search results.
///
/// For [`SortField::AllocatedSize`], entries with `!allocated_size_known` ALWAYS
/// sort **after** known entries in BOTH ascending and descending order.
#[must_use]
pub fn result_cmp(
    left: &SearchResult,
    right: &SearchResult,
    field: SortField,
    descending: bool,
    scope_path: &str,
) -> Ordering {
    let primary = match field {
        SortField::Relevance => {
            let mut ord = (left.tier as u8).cmp(&(right.tier as u8));
            if ord == Ordering::Equal {
                ord = folder_noise_penalty(&left.candidate.folder)
                    .cmp(&folder_noise_penalty(&right.candidate.folder));
            }
            if ord == Ordering::Equal {
                ord = utf16_len(&left.candidate.name).cmp(&utf16_len(&right.candidate.name));
            }
            if ord == Ordering::Equal && !scope_path.is_empty() {
                let left_rank =
                    i32::from(!is_in_or_under_scope(&left.candidate.folder, scope_path));
                let right_rank =
                    i32::from(!is_in_or_under_scope(&right.candidate.folder, scope_path));
                ord = left_rank.cmp(&right_rank);
            }
            if ord == Ordering::Equal {
                ord = utf16_len(&left.candidate.folder).cmp(&utf16_len(&right.candidate.folder));
            }
            ord
        }
        SortField::Name => compare_ordinal(&left.candidate.name, &right.candidate.name),
        SortField::Path => compare_ordinal(&left.candidate.folder, &right.candidate.folder),
        SortField::Size => left.candidate.size_bytes.cmp(&right.candidate.size_bytes),
        SortField::Modified => left
            .candidate
            .modified_time
            .cmp(&right.candidate.modified_time),
        SortField::Created => left
            .candidate
            .created_time
            .cmp(&right.candidate.created_time),
        SortField::AllocatedSize => {
            let left_known = left.candidate.allocated_size_known;
            let right_known = right.candidate.allocated_size_known;
            if left_known != right_known {
                return if left_known {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
            }
            if left_known {
                left.candidate
                    .allocated_size_bytes
                    .cmp(&right.candidate.allocated_size_bytes)
            } else {
                Ordering::Equal
            }
        }
    };

    if primary != Ordering::Equal {
        return if descending {
            primary.reverse()
        } else {
            primary
        };
    }

    let by_name = compare_ordinal(&left.candidate.name, &right.candidate.name);
    if by_name != Ordering::Equal {
        return by_name;
    }
    let by_folder = compare_ordinal(&left.candidate.folder, &right.candidate.folder);
    if by_folder != Ordering::Equal {
        return by_folder;
    }
    let by_vol = left.candidate.volume_id.cmp(&right.candidate.volume_id);
    if by_vol != Ordering::Equal {
        return by_vol;
    }
    left.candidate.id.cmp(&right.candidate.id)
}

/// Returns `true` if `left` strictly precedes `right` under [`result_cmp`].
#[must_use]
pub fn result_less(
    left: &SearchResult,
    right: &SearchResult,
    field: SortField,
    descending: bool,
    scope_path: &str,
) -> bool {
    result_cmp(left, right, field, descending, scope_path) == Ordering::Less
}

/// Sorts `results` in-place using [`result_cmp`] with an empty scope path.
pub fn sort_results(results: &mut [SearchResult], field: SortField, descending: bool) {
    results.sort_by(|a, b| result_cmp(a, b, field, descending, ""));
}

struct HeapItem {
    result: SearchResult,
    field: SortField,
    descending: bool,
    scope_path: Arc<str>,
    noise_penalty: i32,
    name_utf16_len: usize,
    folder_utf16_len: usize,
    out_of_scope_rank: i32,
}

impl HeapItem {
    fn new(result: SearchResult, field: SortField, descending: bool, scope_path: Arc<str>) -> Self {
        let (noise_penalty, name_utf16_len, folder_utf16_len, out_of_scope_rank) =
            if field == SortField::Relevance {
                let noise = folder_noise_penalty(&result.candidate.folder);
                let name_len = utf16_len(&result.candidate.name);
                let folder_len = utf16_len(&result.candidate.folder);
                let rank = if scope_path.is_empty() {
                    0
                } else {
                    i32::from(!is_in_or_under_scope(&result.candidate.folder, &scope_path))
                };
                (noise, name_len, folder_len, rank)
            } else {
                (0, 0, 0, 0)
            };
        Self {
            result,
            field,
            descending,
            scope_path,
            noise_penalty,
            name_utf16_len,
            folder_utf16_len,
            out_of_scope_rank,
        }
    }
}

impl PartialEq for HeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for HeapItem {}

impl PartialOrd for HeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapItem {
    fn cmp(&self, other: &Self) -> Ordering {
        if self.field == SortField::Relevance {
            let mut ord = (self.result.tier as u8).cmp(&(other.result.tier as u8));
            if ord == Ordering::Equal {
                ord = self.noise_penalty.cmp(&other.noise_penalty);
            }
            if ord == Ordering::Equal {
                ord = self.name_utf16_len.cmp(&other.name_utf16_len);
            }
            if ord == Ordering::Equal && !self.scope_path.is_empty() {
                ord = self.out_of_scope_rank.cmp(&other.out_of_scope_rank);
            }
            if ord == Ordering::Equal {
                ord = self.folder_utf16_len.cmp(&other.folder_utf16_len);
            }
            if ord != Ordering::Equal {
                return if self.descending { ord.reverse() } else { ord };
            }
            let by_name =
                compare_ordinal(&self.result.candidate.name, &other.result.candidate.name);
            if by_name != Ordering::Equal {
                return by_name;
            }
            let by_folder = compare_ordinal(
                &self.result.candidate.folder,
                &other.result.candidate.folder,
            );
            if by_folder != Ordering::Equal {
                return by_folder;
            }
            let by_vol = self
                .result
                .candidate
                .volume_id
                .cmp(&other.result.candidate.volume_id);
            if by_vol != Ordering::Equal {
                return by_vol;
            }
            return self.result.candidate.id.cmp(&other.result.candidate.id);
        }
        result_cmp(
            &self.result,
            &other.result,
            self.field,
            self.descending,
            &self.scope_path,
        )
    }
}

/// Bounded top-N search accumulator with `admit_view` pre-materialization pruning
/// and cooperative cancellation.
pub struct SearchAccumulator<'a> {
    request: &'a SearchRequest,
    cancelled: Option<&'a dyn Fn() -> bool>,
    diagnostics: Option<&'a mut SearchDiagnostics>,
    folder_needed_for_evaluation: bool,
    scope_path_arc: Arc<str>,
    primary_needle: Option<AsciiFoldNeedle>,
    heap: BinaryHeap<HeapItem>,
    unbounded: Vec<SearchResult>,
    response: SearchResponse,
}

impl<'a> SearchAccumulator<'a> {
    #[must_use]
    pub fn new(
        request: &'a SearchRequest,
        cancelled: Option<&'a dyn Fn() -> bool>,
        diagnostics: Option<&'a mut SearchDiagnostics>,
    ) -> Self {
        let folder_needed =
            request.scope != SearchScope::AllIndexedLocations || request.query.requires_folder;
        let scope_path_arc: Arc<str> = Arc::from(request.scope_path.as_str());
        let primary_needle = if request.query.primary_term.is_empty() {
            None
        } else {
            Some(AsciiFoldNeedle::new(&request.query.primary_term))
        };
        Self {
            request,
            cancelled,
            diagnostics,
            folder_needed_for_evaluation: folder_needed,
            scope_path_arc,
            primary_needle,
            heap: BinaryHeap::new(),
            unbounded: Vec::new(),
            response: SearchResponse::default(),
        }
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.response.cancelled
    }

    pub fn add(
        &mut self,
        candidate: Candidate,
        materialize: Option<&dyn Fn(&mut Candidate) -> bool>,
    ) -> bool {
        self.add_impl(candidate, materialize, false)
    }

    pub fn add_view_matched(
        &mut self,
        candidate: Candidate,
        materialize: Option<&dyn Fn(&mut Candidate) -> bool>,
    ) -> bool {
        self.add_impl(candidate, materialize, true)
    }

    /// Returns `true` when the accumulator can soundly pre-prune non-matching candidates
    /// **before** evaluating query predicates without affecting `truncated` semantics or
    /// diagnostic counters.
    #[must_use]
    pub fn can_pre_prune_before_match(&self) -> bool {
        !self.response.cancelled
            && self.response.truncated
            && self.diagnostics.is_none()
            && self.request.max_results != 0
            && self.heap.len() >= self.request.max_results
            && self.request.candidate_filter.is_none()
            && !self.request.candidate_filter_requires_folder
            && !self.folder_needed_for_evaluation
            && self.request.sort_field != SortField::Path
    }

    /// Conservative read-only top-N admission test without mutating `truncated`.
    ///
    /// Returns `false` if cancellation was observed or `candidate` is strictly worse
    /// than the current worst retained result.
    #[must_use]
    pub fn would_admit_view(&self, candidate: &CandidateView<'_>) -> bool {
        if self.response.cancelled {
            return false;
        }
        if self.request.max_results == 0 || self.heap.len() < self.request.max_results {
            return true;
        }
        if self.request.candidate_filter.is_some()
            || self.request.candidate_filter_requires_folder
            || self.folder_needed_for_evaluation
        {
            return true;
        }
        let Some(worst_item) = self.heap.peek() else {
            return true;
        };
        let worst = &worst_item.result;
        let descending = self.request.descending;
        match self.request.sort_field {
            SortField::Relevance => {
                let worst_noise = worst_item.noise_penalty;
                let worst_name_len = worst_item.name_utf16_len;
                let Some(needle) = &self.primary_needle else {
                    // Empty primary term always classifies as MatchTier::Substring.
                    if !descending {
                        return worst_noise > 0 || candidate.name.len() <= worst_name_len;
                    }
                    return worst_noise < K_MAX_FOLDER_NOISE_PENALTY
                        || candidate.name.len() >= worst_name_len;
                };
                if !descending && needle.ascii && !needle.folded.is_empty() {
                    let term_len = needle.folded.len();
                    let first_folded = u16::from(needle.folded[0]);
                    let fold_u16 = |ch: u16| -> u16 {
                        if (b'A' as u16..=b'Z' as u16).contains(&ch) {
                            ch + (b'a' - b'A') as u16
                        } else {
                            ch
                        }
                    };
                    if worst.tier == MatchTier::Exact {
                        if worst_noise == 0 && candidate.name.len() > worst_name_len {
                            return false;
                        }
                        if candidate.name.len() < term_len
                            || fold_u16(candidate.name[0]) != first_folded
                        {
                            return false;
                        }
                    } else if worst.tier == MatchTier::Prefix {
                        if candidate.name.len() < term_len
                            || fold_u16(candidate.name[0]) != first_folded
                        {
                            return false;
                        }
                        if worst_noise == 0
                            && candidate.name.len() > worst_name_len
                            && candidate.name.get(term_len) != Some(&(b'.' as u16))
                        {
                            return false;
                        }
                    }
                }
                let cand_tier = classify_match_view_with_needle(candidate.name, needle);
                let tier_diff = (cand_tier as i32) - (worst.tier as i32);
                if tier_diff != 0 {
                    if descending {
                        tier_diff >= 0
                    } else {
                        tier_diff <= 0
                    }
                } else if !descending {
                    worst_noise > 0 || candidate.name.len() <= worst_name_len
                } else {
                    worst_noise < K_MAX_FOLDER_NOISE_PENALTY
                        || candidate.name.len() >= worst_name_len
                }
            }
            SortField::Name => {
                let ord = compare_ordinal_u16_str(candidate.name, &worst.candidate.name);
                if descending {
                    ord != Ordering::Less
                } else {
                    ord != Ordering::Greater
                }
            }
            SortField::Size => {
                let ord = candidate.size_bytes.cmp(&worst.candidate.size_bytes);
                if descending {
                    ord != Ordering::Less
                } else {
                    ord != Ordering::Greater
                }
            }
            SortField::Modified => {
                let ord = candidate.modified_time.cmp(&worst.candidate.modified_time);
                if descending {
                    ord != Ordering::Less
                } else {
                    ord != Ordering::Greater
                }
            }
            SortField::Created => {
                let ord = candidate.created_time.cmp(&worst.candidate.created_time);
                if descending {
                    ord != Ordering::Less
                } else {
                    ord != Ordering::Greater
                }
            }
            SortField::AllocatedSize => {
                let view_known = candidate.allocated_size_known;
                let worst_known = worst.candidate.allocated_size_known;
                if view_known != worst_known {
                    view_known
                } else if !view_known {
                    true
                } else {
                    let ord = candidate
                        .allocated_size_bytes
                        .cmp(&worst.candidate.allocated_size_bytes);
                    if descending {
                        ord != Ordering::Less
                    } else {
                        ord != Ordering::Greater
                    }
                }
            }
            SortField::Path => true,
        }
    }

    /// Conservative pre-materialization top-N admission test.
    ///
    /// Returns `false` if cancellation was observed or `candidate` is strictly worse
    /// than the current worst retained result (setting `truncated = true`).
    pub fn admit_view(&mut self, candidate: &CandidateView<'_>) -> bool {
        if self.response.cancelled {
            return false;
        }
        if self.would_admit_view(candidate) {
            return true;
        }
        self.response.truncated = true;
        false
    }

    fn add_impl(
        &mut self,
        mut candidate: Candidate,
        materialize: Option<&dyn Fn(&mut Candidate) -> bool>,
        query_predicates_already_evaluated: bool,
    ) -> bool {
        if self.response.cancelled {
            return false;
        }
        let chunk_size = self.request.chunk_size.max(1);
        if self.response.candidates_visited.is_multiple_of(chunk_size)
            && self.cancelled.is_some_and(|cb| cb())
        {
            self.response.cancelled = true;
            self.response.results.clear();
            self.heap.clear();
            self.unbounded.clear();
            return false;
        }
        self.response.candidates_visited += 1;

        if !query_predicates_already_evaluated
            && !self.request.query.matches_without_folder(&candidate)
        {
            return true;
        }
        let mut materialized = false;
        if (self.folder_needed_for_evaluation || self.request.candidate_filter_requires_folder)
            && let Some(mat) = materialize
        {
            if !mat(&mut candidate) {
                return true;
            }
            materialized = true;
        }
        if let Some(filter) = &self.request.candidate_filter
            && !filter(&candidate)
        {
            return true;
        }
        if !in_scope(
            &candidate,
            self.request.scope,
            &self.request.scope_path,
            self.request.persistent_only,
        ) {
            return true;
        }
        if !query_predicates_already_evaluated && !self.request.query.matches(&candidate) {
            return true;
        }
        if !materialized
            && !self.folder_needed_for_evaluation
            && let Some(mat) = materialize
            && !mat(&mut candidate)
        {
            return true;
        }

        let tier = classify_match(&candidate, &self.request.query.primary_term);
        let result = SearchResult { candidate, tier };
        if let Some(diag) = self.diagnostics.as_deref_mut() {
            diag.matched_rows += 1;
        }
        if self.request.max_results != 0 {
            self.heap.push(HeapItem::new(
                result,
                self.request.sort_field,
                self.request.descending,
                Arc::clone(&self.scope_path_arc),
            ));
            if self.heap.len() > self.request.max_results {
                let _ = self.heap.pop();
                self.response.truncated = true;
            }
        } else {
            self.unbounded.push(result);
        }
        true
    }

    #[must_use]
    pub fn finish(mut self) -> SearchResponse {
        if self.response.cancelled {
            self.response.results.clear();
            return self.response;
        }
        let mut results = if self.request.max_results != 0 {
            self.heap.into_vec().into_iter().map(|h| h.result).collect()
        } else {
            self.unbounded
        };
        let field = self.request.sort_field;
        let descending = self.request.descending;
        let scope_path = &self.request.scope_path;
        results.sort_by(|a, b| result_cmp(a, b, field, descending, scope_path));
        self.response.results = results;
        self.response
    }
}

/// Executes a search over an immutable slice of [`Candidate`]s.
pub fn execute_search(
    candidates: &[Candidate],
    request: &SearchRequest,
    cancelled: Option<&dyn Fn() -> bool>,
) -> SearchResponse {
    let mut acc = SearchAccumulator::new(request, cancelled, None);
    for candidate in candidates {
        if !acc.add(candidate.clone(), None) {
            break;
        }
    }
    acc.finish()
}

/// Executes a search over mutable [`Candidate`]s using a lazy `materialize` callback.
pub fn execute_search_lazy(
    candidates: &mut [Candidate],
    request: &SearchRequest,
    materialize: &dyn Fn(&mut Candidate) -> bool,
    cancelled: Option<&dyn Fn() -> bool>,
) -> SearchResponse {
    let mut acc = SearchAccumulator::new(request, cancelled, None);
    for candidate in candidates {
        if !acc.add(candidate.clone(), Some(materialize)) {
            break;
        }
    }
    acc.finish()
}

/// Executes a search over borrowed [`CandidateView`]s emitted by `enumerate`.
pub fn execute_search_views(
    enumerate: impl FnOnce(&mut dyn FnMut(&CandidateView<'_>) -> bool),
    request: &SearchRequest,
    materialize: &dyn Fn(&CandidateView<'_>) -> Option<Candidate>,
    cancelled: Option<&dyn Fn() -> bool>,
    mut diagnostics: Option<&mut SearchDiagnostics>,
) -> SearchResponse {
    if !request.query.view_compatible {
        return SearchResponse::default();
    }
    let chunk_size = request.chunk_size.max(1);
    let folder_needed =
        request.scope != SearchScope::AllIndexedLocations || request.query.requires_folder;
    let scope_path_arc: Arc<str> = Arc::from(request.scope_path.as_str());
    let mut response = SearchResponse::default();
    let mut heap: BinaryHeap<HeapItem> = BinaryHeap::new();
    let mut unbounded: Vec<SearchResult> = Vec::new();
    let mut stopped = false;

    enumerate(&mut |candidate: &CandidateView<'_>| {
        if stopped {
            return false;
        }
        if response.candidates_visited.is_multiple_of(chunk_size)
            && cancelled.is_some_and(|cb| cb())
        {
            response.cancelled = true;
            response.results.clear();
            stopped = true;
            return false;
        }
        response.candidates_visited += 1;
        if diagnostics.as_ref().is_some_and(|d| d.projection_only) {
            return true;
        }
        if request.persistent_only && !candidate.persistent_indexed {
            return true;
        }
        if let Some(diag) = diagnostics.as_deref_mut() {
            diag.path_needed_decisions += 1;
        }

        let owned = if folder_needed {
            let match_diag = diagnostics.as_deref_mut().map(|d| &mut d.match_diag);
            if !request
                .query
                .matches_view_without_folder(candidate, match_diag)
            {
                return true;
            }
            if let Some(diag) = diagnostics.as_deref_mut() {
                diag.path_lookups += 1;
            }
            let Some(owned) = materialize(candidate) else {
                return true;
            };
            if let Some(filter) = &request.candidate_filter
                && !filter(&owned)
            {
                return true;
            }
            if !in_scope(
                &owned,
                request.scope,
                &request.scope_path,
                request.persistent_only,
            ) || !request.query.matches(&owned)
            {
                return true;
            }
            owned
        } else {
            let match_diag = diagnostics.as_deref_mut().map(|d| &mut d.match_diag);
            if !request.query.matches_view(candidate, match_diag) {
                return true;
            }
            if let Some(diag) = diagnostics.as_deref_mut() {
                diag.path_lookups += 1;
            }
            let Some(owned) = materialize(candidate) else {
                return true;
            };
            if let Some(filter) = &request.candidate_filter
                && !filter(&owned)
            {
                return true;
            }
            if request.persistent_only && !owned.persistent_indexed {
                return true;
            }
            owned
        };

        let matched_start = diagnostics.as_ref().map(|_| Instant::now());
        let tier = classify_match(&owned, &request.query.primary_term);
        let result = SearchResult {
            candidate: owned,
            tier,
        };
        if let (Some(diag), Some(t0)) = (diagnostics.as_deref_mut(), matched_start) {
            diag.matched_rows += 1;
            diag.matched_row_handling_ms += t0.elapsed().as_secs_f64() * 1000.0;
        }
        if request.max_results != 0 {
            heap.push(HeapItem::new(
                result,
                request.sort_field,
                request.descending,
                Arc::clone(&scope_path_arc),
            ));
            if heap.len() > request.max_results {
                let _ = heap.pop();
                response.truncated = true;
            }
        } else {
            unbounded.push(result);
        }
        true
    });

    if response.cancelled {
        return response;
    }
    let mut results = if request.max_results != 0 {
        heap.into_vec().into_iter().map(|h| h.result).collect()
    } else {
        unbounded
    };
    results.sort_by(|a, b| {
        result_cmp(
            a,
            b,
            request.sort_field,
            request.descending,
            &request.scope_path,
        )
    });
    response.results = results;
    response
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PathReconstruction {
    pub segments: Vec<String>,
    pub complete: bool,
    pub unresolved_parent_id: u64,
}

/// Reconstructs the path segments from root to `entries[entry_index]`, guarding against cycles.
#[must_use]
pub fn reconstruct_path(entries: &[Candidate], entry_index: usize) -> PathReconstruction {
    let mut result = PathReconstruction::default();
    let Some(mut current) = entries.get(entry_index) else {
        return result;
    };
    let mut by_id: HashMap<(i64, u64), &Candidate> = HashMap::with_capacity(entries.len());
    for entry in entries {
        by_id.insert((entry.volume_id, entry.id), entry);
    }
    let mut seen: HashSet<(i64, u64)> = HashSet::new();
    loop {
        if !seen.insert((current.volume_id, current.id)) {
            result.unresolved_parent_id = current.id;
            break;
        }
        result.segments.push(current.name.clone());
        if current.parent_id == 0 || current.parent_id == current.id {
            result.complete = true;
            break;
        }
        match by_id.get(&(current.volume_id, current.parent_id)) {
            Some(parent) => current = parent,
            None => {
                result.unresolved_parent_id = current.parent_id;
                break;
            }
        }
    }
    result.segments.reverse();
    result
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::query::{FilterRegistry, parse_query};

    fn make_cand(
        name: &str,
        folder: &str,
        size_bytes: u64,
        allocated_bytes: u64,
        allocated_known: bool,
        id: u64,
    ) -> Candidate {
        Candidate {
            name: name.to_string(),
            folder: folder.to_string(),
            size_bytes,
            modified_time: 1000 + id,
            is_directory: false,
            created_time: 500 + id,
            volume_id: 1,
            id,
            parent_id: 0,
            persistent_indexed: true,
            allocated_size_bytes: allocated_bytes,
            allocated_size_known: allocated_known,
            is_hidden: false,
        }
    }

    #[test]
    fn scope_component_boundary_and_match_tier_parity() {
        let reg = FilterRegistry::with_defaults();
        let candidates = vec![
            make_cand("app.exe", r"C:\App", 100, 4096, true, 1),
            make_cand("app_config.json", r"C:\App\Sub", 100, 4096, true, 2),
            make_cand("my_app_tool.bin", r"C:\AppData", 100, 4096, true, 3),
            Candidate {
                persistent_indexed: false,
                ..make_cand("degraded_app.txt", r"C:\App", 100, 0, false, 4)
            },
        ];

        let req = SearchRequest {
            query: parse_query("app", reg),
            scope: SearchScope::CurrentFolderAndSubfolders,
            scope_path: r"C:\App".to_string(),
            persistent_only: true,
            ..Default::default()
        };
        let resp = execute_search(&candidates, &req, None);
        assert_eq!(resp.results.len(), 2);
        assert_eq!(resp.results[0].candidate.id, 1);
        assert_eq!(resp.results[0].tier, MatchTier::Exact);
        assert_eq!(resp.results[1].candidate.id, 2);
        assert_eq!(resp.results[1].tier, MatchTier::Prefix);

        for c in &candidates {
            let mut buf = Vec::new();
            let v = CandidateView::from_candidate(c, &mut buf);
            assert_eq!(classify_match(c, "app"), classify_match_view(v.name, "app"));
            assert_eq!(classify_match(c, ""), classify_match_view(v.name, ""));
        }
    }

    #[test]
    fn top_n_heap_unknown_allocated_last_and_admit_view_parity() {
        let reg = FilterRegistry::with_defaults();
        let items = vec![
            make_cand("item_a.dat", r"C:\D", 500, 0, false, 1),
            make_cand("item_b.dat", r"C:\D", 100, 4096, true, 2),
            make_cand("item_c.dat", r"C:\D", 900, 0, true, 3),
            make_cand("item_d.dat", r"C:\D", 300, 16384, true, 4),
            make_cand("item_e.dat", r"C:\D", 700, 8192, true, 5),
            make_cand("item_f.dat", r"C:\D", 200, 0, false, 6),
        ];

        for desc in [false, true] {
            let full_req = SearchRequest {
                query: parse_query("item", reg),
                sort_field: SortField::AllocatedSize,
                descending: desc,
                ..Default::default()
            };
            let full_resp = execute_search(&items, &full_req, None);
            assert_eq!(full_resp.results.len(), 6);
            for i in 0..4 {
                assert!(full_resp.results[i].candidate.allocated_size_known);
            }
            assert!(!full_resp.results[4].candidate.allocated_size_known);
            assert!(!full_resp.results[5].candidate.allocated_size_known);
            if !desc {
                assert_eq!(full_resp.results[0].candidate.allocated_size_bytes, 0);
                assert_eq!(full_resp.results[3].candidate.allocated_size_bytes, 16384);
            } else {
                assert_eq!(full_resp.results[0].candidate.allocated_size_bytes, 16384);
                assert_eq!(full_resp.results[3].candidate.allocated_size_bytes, 0);
            }

            let top_req = SearchRequest {
                max_results: 3,
                ..full_req
            };
            let top_fwd = execute_search(&items, &top_req, None);
            let reversed: Vec<Candidate> = items.iter().rev().cloned().collect();
            let top_rev = execute_search(&reversed, &top_req, None);
            assert!(top_fwd.truncated);
            assert!(top_rev.truncated);

            let mut acc = SearchAccumulator::new(&top_req, None, None);
            for c in &reversed {
                let mut buf = Vec::new();
                let v = CandidateView::from_candidate(c, &mut buf);
                if !top_req.query.matches_view(&v, None) {
                    continue;
                }
                if !acc.admit_view(&v) {
                    continue;
                }
                assert!(acc.add_view_matched(c.clone(), None));
            }
            let acc_resp = acc.finish();
            assert_eq!(acc_resp.results.len(), 3);
            assert!(acc_resp.truncated);

            for i in 0..3 {
                assert_eq!(
                    top_fwd.results[i].candidate.id,
                    full_resp.results[i].candidate.id
                );
                assert_eq!(
                    top_rev.results[i].candidate.id,
                    full_resp.results[i].candidate.id
                );
                assert_eq!(
                    acc_resp.results[i].candidate.id,
                    full_resp.results[i].candidate.id
                );
            }
        }
    }

    #[test]
    fn word_boundary_trailing_slash_and_relevance_noise_parity() {
        let cases = [
            ("engine.exe", MatchTier::Exact),
            ("engine_core.cpp", MatchTier::Prefix),
            ("fast_engine.cpp", MatchTier::WordBoundary),
            ("fast-engine.cpp", MatchTier::WordBoundary),
            ("fast engine.cpp", MatchTier::WordBoundary),
            ("fast.engine.cpp", MatchTier::WordBoundary),
            ("FastFilesEngine.exe", MatchTier::WordBoundary),
            ("preengine.cpp", MatchTier::Substring),
            ("MYENGINE.exe", MatchTier::Substring),
            ("unrelated.txt", MatchTier::PathOnly),
        ];
        for (name, expected) in cases {
            let c = make_cand(name, r"C:\Work", 100, 4096, true, 1);
            let mut buf = Vec::new();
            let v = CandidateView::from_candidate(&c, &mut buf);
            assert_eq!(classify_match(&c, "engine"), expected, "owned: {name}");
            assert_eq!(
                classify_match_view(v.name, "engine"),
                expected,
                "view: {name}"
            );
        }

        let reg = FilterRegistry::with_defaults();
        let scope_corpus = vec![
            make_cand("a.txt", r"C:\Users", 10, 4096, true, 1),
            make_cand("b.txt", r"C:\Users\", 10, 4096, true, 2),
            make_cand("c.txt", r"C:\Users\Alice", 10, 4096, true, 3),
            make_cand("d.txt", r"C:\UsersBackup", 10, 4096, true, 4),
            make_cand("e.txt", r"C:\", 10, 4096, true, 5),
        ];
        let cur_req = SearchRequest {
            query: parse_query("ext:txt", reg),
            scope: SearchScope::CurrentFolder,
            scope_path: r"C:\Users\".to_string(),
            ..Default::default()
        };
        let cur_resp = execute_search(&scope_corpus, &cur_req, None);
        assert_eq!(
            cur_resp
                .results
                .iter()
                .map(|r| r.candidate.id)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );

        let sub_req = SearchRequest {
            scope: SearchScope::CurrentFolderAndSubfolders,
            ..cur_req.clone()
        };
        let sub_resp = execute_search(&scope_corpus, &sub_req, None);
        assert_eq!(
            sub_resp
                .results
                .iter()
                .map(|r| r.candidate.id)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );

        let root_req = SearchRequest {
            scope_path: r"C:\".to_string(),
            ..cur_req
        };
        let root_resp = execute_search(&scope_corpus, &root_req, None);
        assert_eq!(
            root_resp
                .results
                .iter()
                .map(|r| r.candidate.id)
                .collect::<Vec<_>>(),
            vec![5]
        );

        // Noisy paths demotion & AdmitView parity.
        let items = vec![
            make_cand(
                "config1.h",
                r"C:\Windows\WinSxS\amd64_pkg",
                100,
                4096,
                true,
                1,
            ),
            make_cand("config2.h", r"C:\Proj\node_modules\pkg", 100, 4096, true, 2),
            make_cand("config3.h", r"C:\Proj\.git\hooks", 100, 4096, true, 3),
            make_cand(
                "config_app_settings.json",
                r"C:\Proj\src",
                100,
                4096,
                true,
                4,
            ),
            make_cand(
                "config_user_profile.json",
                r"C:\Users\Alice\App",
                100,
                4096,
                true,
                5,
            ),
        ];
        let full_req = SearchRequest {
            query: parse_query("config", reg),
            sort_field: SortField::Relevance,
            descending: false,
            ..Default::default()
        };
        let full_resp = execute_search(&items, &full_req, None);
        assert_eq!(full_resp.results[0].candidate.id, 4);
        assert_eq!(full_resp.results[1].candidate.id, 5);

        for desc in [false, true] {
            let top_req = SearchRequest {
                query: parse_query("config", reg),
                sort_field: SortField::Relevance,
                descending: desc,
                max_results: 2,
                ..Default::default()
            };
            let expected = execute_search(&items, &top_req, None);
            let reversed: Vec<Candidate> = items.iter().rev().cloned().collect();
            for order in [&items, &reversed] {
                let mut acc = SearchAccumulator::new(&top_req, None, None);
                for c in order {
                    let mut buf = Vec::new();
                    let v = CandidateView::from_candidate(c, &mut buf);
                    if !top_req.query.matches_view(&v, None) {
                        continue;
                    }
                    if !acc.admit_view(&v) {
                        continue;
                    }
                    assert!(acc.add_view_matched(c.clone(), None));
                }
                let actual = acc.finish();
                assert!(actual.truncated);
                assert_eq!(actual.results.len(), 2);
                assert_eq!(
                    actual.results[0].candidate.id,
                    expected.results[0].candidate.id
                );
                assert_eq!(
                    actual.results[1].candidate.id,
                    expected.results[1].candidate.id
                );
            }
        }
    }

    #[test]
    fn cancellation_and_reconstruct_path() {
        let reg = FilterRegistry::with_defaults();
        let items: Vec<Candidate> = (1..=20)
            .map(|i| make_cand("match.txt", r"C:\D", i, i, true, i))
            .collect();
        let req = SearchRequest {
            query: parse_query("match", reg),
            chunk_size: 4,
            ..Default::default()
        };
        let checks = Cell::new(0usize);
        let cancel_fn = || {
            let c = checks.get() + 1;
            checks.set(c);
            c >= 2
        };
        let cancelled = execute_search(&items, &req, Some(&cancel_fn));
        assert!(cancelled.cancelled);
        assert!(cancelled.results.is_empty());
        assert!(cancelled.candidates_visited < items.len());

        let tree = vec![
            Candidate {
                is_directory: true,
                parent_id: 1,
                ..make_cand("C:", "", 0, 0, true, 1)
            },
            Candidate {
                is_directory: true,
                parent_id: 1,
                ..make_cand("Work", "", 0, 0, true, 2)
            },
            Candidate {
                parent_id: 2,
                ..make_cand("Doc.txt", "", 10, 10, true, 3)
            },
            Candidate {
                is_directory: true,
                parent_id: 11,
                ..make_cand("CycleA", "", 0, 0, true, 10)
            },
            Candidate {
                is_directory: true,
                parent_id: 10,
                ..make_cand("CycleB", "", 0, 0, true, 11)
            },
        ];
        let ok = reconstruct_path(&tree, 2);
        assert!(ok.complete);
        assert_eq!(ok.segments, vec!["C:", "Work", "Doc.txt"]);

        let cycle = reconstruct_path(&tree, 3);
        assert!(!cycle.complete);
        assert_ne!(cycle.unresolved_parent_id, 0);
    }

    #[test]
    fn execute_search_views_and_lazy_with_diagnostics() {
        let reg = FilterRegistry::with_defaults();
        let mut items = vec![
            make_cand("alpha.txt", "", 100, 4096, true, 1),
            make_cand("beta.log", "", 200, 4096, true, 2),
            make_cand("alpha_two.txt", "", 300, 8192, true, 3),
        ];
        let req = SearchRequest {
            query: parse_query("alpha", reg),
            scope: SearchScope::CurrentFolderAndSubfolders,
            scope_path: r"C:\Work".to_string(),
            sort_field: SortField::Size,
            descending: true,
            max_results: 1,
            ..Default::default()
        };

        let lazy_resp = execute_search_lazy(
            &mut items,
            &req,
            &|c| {
                c.folder = if c.id == 1 {
                    r"C:\Work".to_string()
                } else {
                    r"C:\Other".to_string()
                };
                true
            },
            None,
        );
        assert_eq!(lazy_resp.results.len(), 1);
        assert_eq!(lazy_resp.results[0].candidate.id, 1);

        let mut diag = SearchDiagnostics::default();
        let view_req = SearchRequest {
            query: parse_query("alpha", reg),
            sort_field: SortField::Name,
            max_results: 1,
            ..Default::default()
        };
        let source = vec![
            make_cand("alpha_two.txt", r"C:\Work", 300, 8192, true, 3),
            make_cand("alpha.txt", r"C:\Work", 100, 4096, true, 1),
            make_cand("beta.log", r"C:\Work", 200, 4096, true, 2),
        ];
        let view_resp = execute_search_views(
            |visit| {
                for c in &source {
                    let mut buf = Vec::new();
                    let v = CandidateView::from_candidate(c, &mut buf);
                    if !visit(&v) {
                        break;
                    }
                }
            },
            &view_req,
            &|v| source.iter().find(|c| c.id == v.id).cloned(),
            None,
            Some(&mut diag),
        );
        assert!(view_resp.truncated);
        assert_eq!(view_resp.results.len(), 1);
        assert_eq!(view_resp.results[0].candidate.id, 1);
        assert_eq!(diag.matched_rows, 2);
        assert_eq!(diag.match_diag.predicate_evaluations, 3);
    }

    #[test]
    fn pre_match_top_n_pruning_preserves_exact_results_and_truncation() {
        let reg = FilterRegistry::with_defaults();
        let corpus = vec![
            make_cand("alpha.txt", r"C:\Work", 500, 4096, true, 1),
            make_cand("alpha_a.txt", r"C:\Work", 400, 4096, true, 2),
            make_cand("alpha_bb.txt", r"C:\Work", 300, 4096, true, 3),
            make_cand("zz_alpha_long.txt", r"C:\Work", 100, 4096, true, 4),
            make_cand("beta_nomatch.txt", r"C:\Work", 50, 4096, true, 5),
            make_cand("alpha.longextension", r"C:\Work", 200, 4096, true, 6),
            make_cand("alpha_ccc.txt", r"C:\Work", 900, 4096, true, 7),
        ];

        for &(sort_field, descending) in &[
            (SortField::Relevance, false),
            (SortField::Name, false),
            (SortField::Name, true),
            (SortField::Size, false),
            (SortField::Size, true),
            (SortField::AllocatedSize, false),
            (SortField::Path, false),
        ] {
            let req = SearchRequest {
                query: parse_query("alpha", reg),
                sort_field,
                descending,
                max_results: 2,
                ..Default::default()
            };
            let baseline = execute_search(&corpus, &req, None);

            let mut acc = SearchAccumulator::new(&req, None, None);
            let mut pre_pruned = 0usize;
            for c in &corpus {
                let mut buf = Vec::new();
                let view = CandidateView::from_candidate(c, &mut buf);
                if acc.can_pre_prune_before_match() && !acc.would_admit_view(&view) {
                    pre_pruned += 1;
                    continue;
                }
                if !req.query.matches_view(&view, None) {
                    continue;
                }
                if !acc.admit_view(&view) {
                    continue;
                }
                acc.add_view_matched(c.clone(), None);
            }
            let actual = acc.finish();
            assert_eq!(
                actual.truncated, baseline.truncated,
                "truncated mismatch for {sort_field:?} desc={descending}"
            );
            assert_eq!(
                actual.results, baseline.results,
                "results mismatch for {sort_field:?} desc={descending}"
            );
            if sort_field == SortField::Path {
                assert_eq!(pre_pruned, 0, "Path sort must never pre-prune");
            }
        }

        // Before truncation (exact capacity matches, no overflow), `can_pre_prune_before_match`
        // must remain `false` so non-matching rows cannot falsely trigger truncation.
        let req_exact = SearchRequest {
            query: parse_query("alpha", reg),
            sort_field: SortField::Relevance,
            max_results: 2,
            ..Default::default()
        };
        let mut acc = SearchAccumulator::new(&req_exact, None, None);
        acc.add_view_matched(corpus[0].clone(), None);
        acc.add_view_matched(corpus[1].clone(), None);
        assert!(!acc.can_pre_prune_before_match());
        // Adding a 3rd match triggers truncation and enables pre-pruning.
        acc.add_view_matched(corpus[2].clone(), None);
        assert!(acc.can_pre_prune_before_match());
        // Diagnostics enabled must disable pre-pruning.
        let mut diag = SearchDiagnostics::default();
        let mut acc_diag = SearchAccumulator::new(&req_exact, None, Some(&mut diag));
        acc_diag.add_view_matched(corpus[0].clone(), None);
        acc_diag.add_view_matched(corpus[1].clone(), None);
        acc_diag.add_view_matched(corpus[2].clone(), None);
        assert!(!acc_diag.can_pre_prune_before_match());
    }
}
