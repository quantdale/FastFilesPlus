//! Search query tokenizer, `FilterRegistry`, `Candidate`/`CandidateView`, and `parse_query`.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use regex::RegexBuilder;
use windows_sys::Win32::Foundation::SYSTEMTIME;

use crate::needle::{
    AsciiFoldNeedle, fold_ascii_u16, glob_matches, glob_matches_u16, has_ordinal_extension,
    has_ordinal_extension_u16, is_ascii_u16, ordinal_equal, ordinal_equal_u16,
};
use crate::path::same_volume;
use crate::win32;

const K_FILETIME_TICKS_PER_DAY: u64 = 24 * 60 * 60 * 10_000_000;
const K_KIB: u64 = 1024;
const K_MIB: u64 = 1024 * 1024;
const K_GIB: u64 = 1024 * 1024 * 1024;
const K_TIB: u64 = 1024 * 1024 * 1024 * 1024;

/// Owned candidate record evaluated by the canonical search matcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub name: String,
    pub folder: String,
    pub size_bytes: u64,
    pub modified_time: u64,
    pub is_directory: bool,
    pub created_time: u64,
    pub volume_id: i64,
    pub id: u64,
    pub parent_id: u64,
    pub persistent_indexed: bool,
    pub allocated_size_bytes: u64,
    pub allocated_size_known: bool,
}

impl Default for Candidate {
    fn default() -> Self {
        Self {
            name: String::new(),
            folder: String::new(),
            size_bytes: 0,
            modified_time: 0,
            is_directory: false,
            created_time: 0,
            volume_id: 0,
            id: 0,
            parent_id: 0,
            persistent_indexed: true,
            allocated_size_bytes: 0,
            allocated_size_known: false,
        }
    }
}

/// Borrowed projection-backed candidate view (UTF-16 name from `NamePool`, lazy folder).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CandidateView<'a> {
    pub name: &'a [u16],
    pub folder: &'a str,
    pub size_bytes: u64,
    pub modified_time: u64,
    pub is_directory: bool,
    pub created_time: u64,
    pub volume_id: i64,
    pub id: u64,
    pub parent_id: u64,
    pub persistent_indexed: bool,
    pub name_ascii_lower: bool,
    pub allocated_size_bytes: u64,
    pub allocated_size_known: bool,
    pub name_is_ascii: bool,
}

impl Default for CandidateView<'_> {
    fn default() -> Self {
        Self {
            name: &[],
            folder: "",
            size_bytes: 0,
            modified_time: 0,
            is_directory: false,
            created_time: 0,
            volume_id: 0,
            id: 0,
            parent_id: 0,
            persistent_indexed: true,
            name_ascii_lower: false,
            allocated_size_bytes: 0,
            allocated_size_known: false,
            name_is_ascii: false,
        }
    }
}

impl<'a> CandidateView<'a> {
    /// Builds a [`CandidateView`] borrowing `name_buf` populated from `candidate.name`.
    #[must_use]
    pub fn from_candidate(candidate: &'a Candidate, name_buf: &'a mut Vec<u16>) -> Self {
        name_buf.clear();
        name_buf.extend(candidate.name.encode_utf16());
        let name_is_ascii = is_ascii_u16(name_buf);
        let name_ascii_lower = name_is_ascii
            && name_buf
                .iter()
                .all(|&ch| !(b'A' as u16..=b'Z' as u16).contains(&ch));
        Self {
            name: name_buf.as_slice(),
            folder: &candidate.folder,
            size_bytes: candidate.size_bytes,
            modified_time: candidate.modified_time,
            is_directory: candidate.is_directory,
            created_time: candidate.created_time,
            volume_id: candidate.volume_id,
            id: candidate.id,
            parent_id: candidate.parent_id,
            persistent_indexed: candidate.persistent_indexed,
            name_ascii_lower,
            allocated_size_bytes: candidate.allocated_size_bytes,
            allocated_size_known: candidate.allocated_size_known,
            name_is_ascii,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeOp {
    Equal,
    Greater,
    GreaterEqual,
    Less,
    LessEqual,
    Range,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizeFilter {
    pub op: SizeOp,
    pub first: u64,
    pub second: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateOp {
    EqualDay,
    GreaterThan,
    LessThan,
    Range,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DateFilter {
    pub op: DateOp,
    pub first: u64,
    pub second: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterValue {
    Text(String),
    Size(SizeFilter),
    Date(DateFilter),
}

pub type Predicate = Arc<dyn Fn(&Candidate) -> bool + Send + Sync>;
pub type ViewPredicate = Arc<dyn Fn(&CandidateView<'_>) -> bool + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PredicateKind {
    Unknown,
    LiteralName,
    GlobName,
    FolderName,
    Extension,
    Size,
    AllocatedSize,
    Modified,
    Kind,
}

#[derive(Debug, Clone, Default)]
pub struct MatchDiagnostics {
    pub predicate_evaluations: usize,
    pub term_evaluations: usize,
    pub case_insensitive_comparisons: usize,
    pub case_fold_operations: usize,
    pub substring_searches: usize,
    pub glob_matches: usize,
    pub prefix_checks: usize,
    pub extension_predicates: usize,
    pub metadata_predicates: usize,
    pub early_rejects: usize,
    pub predicate_matches: usize,
    pub predicate_dispatch_ms: f64,
    pub substring_matching_ms: f64,
    pub glob_matching_ms: f64,
    pub extension_matching_ms: f64,
    pub metadata_matching_ms: f64,
    pub folder_matching_ms: f64,
}

pub type FilterValueParser = Arc<dyn Fn(&str) -> Option<FilterValue> + Send + Sync>;
pub type PredicateFactory = Arc<dyn Fn(&FilterValue) -> Predicate + Send + Sync>;
pub type ViewPredicateFactory = Arc<dyn Fn(&FilterValue) -> ViewPredicate + Send + Sync>;

#[derive(Clone)]
pub struct FilterDefinition {
    pub parse_value: FilterValueParser,
    pub make_predicate: PredicateFactory,
    pub make_view_predicate: Option<ViewPredicateFactory>,
}

#[derive(Clone, Default)]
pub struct FilterRegistry {
    definitions: HashMap<String, FilterDefinition>,
}

impl FilterRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, key: impl AsRef<str>, definition: FilterDefinition) {
        self.definitions
            .insert(key.as_ref().to_ascii_lowercase(), definition);
    }

    #[must_use]
    pub fn find(&self, key: &str) -> Option<&FilterDefinition> {
        self.definitions.get(&key.to_ascii_lowercase())
    }

    #[must_use]
    pub fn with_defaults() -> &'static Self {
        static DEFAULTS: OnceLock<FilterRegistry> = OnceLock::new();
        DEFAULTS.get_or_init(build_default_registry)
    }
}

#[derive(Clone, Default)]
pub struct QueryBranch {
    pub predicates: Vec<Predicate>,
    pub predicates_without_folder: Vec<Predicate>,
    pub view_predicates: Vec<ViewPredicate>,
    pub view_predicates_without_folder: Vec<ViewPredicate>,
    pub view_predicate_kinds: Vec<PredicateKind>,
    pub view_predicate_without_folder_kinds: Vec<PredicateKind>,
}

#[derive(Clone)]
pub struct Query {
    pub predicates: Vec<Predicate>,
    pub predicates_without_folder: Vec<Predicate>,
    pub view_predicates: Vec<ViewPredicate>,
    pub view_predicates_without_folder: Vec<ViewPredicate>,
    pub view_predicate_kinds: Vec<PredicateKind>,
    pub view_predicate_without_folder_kinds: Vec<PredicateKind>,
    pub or_branches: Vec<QueryBranch>,
    pub highlight_terms: Vec<String>,
    pub unrecognized_keys: Vec<String>,
    pub invalid_filters: Vec<String>,
    pub primary_term: String,
    pub simple_literal_term: String,
    pub simple_literal_needle: Option<AsciiFoldNeedle>,
    pub folded_ascii_literal_terms: Vec<Vec<u16>>,
    pub requires_folder: bool,
    pub view_compatible: bool,
    pub simple_literal_name: bool,
}

impl Default for Query {
    fn default() -> Self {
        Self {
            predicates: Vec::new(),
            predicates_without_folder: Vec::new(),
            view_predicates: Vec::new(),
            view_predicates_without_folder: Vec::new(),
            view_predicate_kinds: Vec::new(),
            view_predicate_without_folder_kinds: Vec::new(),
            or_branches: Vec::new(),
            highlight_terms: Vec::new(),
            unrecognized_keys: Vec::new(),
            invalid_filters: Vec::new(),
            primary_term: String::new(),
            simple_literal_term: String::new(),
            simple_literal_needle: None,
            folded_ascii_literal_terms: Vec::new(),
            requires_folder: false,
            view_compatible: true,
            simple_literal_name: false,
        }
    }
}

impl Query {
    #[must_use]
    pub fn matches(&self, candidate: &Candidate) -> bool {
        if !self.or_branches.is_empty() {
            return self
                .or_branches
                .iter()
                .any(|b| b.predicates.iter().all(|p| p(candidate)));
        }
        self.predicates.iter().all(|p| p(candidate))
    }

    #[must_use]
    pub fn matches_without_folder(&self, candidate: &Candidate) -> bool {
        if !self.or_branches.is_empty() {
            return self
                .or_branches
                .iter()
                .any(|b| b.predicates_without_folder.iter().all(|p| p(candidate)));
        }
        self.predicates_without_folder.iter().all(|p| p(candidate))
    }

    pub fn matches_view(
        &self,
        candidate: &CandidateView<'_>,
        mut diagnostics: Option<&mut MatchDiagnostics>,
    ) -> bool {
        if !self.view_compatible {
            return false;
        }
        if !self.or_branches.is_empty() {
            return self.or_branches.iter().any(|b| {
                evaluate_view_predicates(
                    &b.view_predicates,
                    &b.view_predicate_kinds,
                    candidate,
                    diagnostics.as_deref_mut(),
                )
            });
        }
        if self.simple_literal_name {
            return evaluate_simple_literal(self, candidate, diagnostics);
        }
        evaluate_view_predicates(
            &self.view_predicates,
            &self.view_predicate_kinds,
            candidate,
            diagnostics,
        )
    }

    pub fn matches_view_without_folder(
        &self,
        candidate: &CandidateView<'_>,
        mut diagnostics: Option<&mut MatchDiagnostics>,
    ) -> bool {
        if !self.view_compatible {
            return false;
        }
        if !self.or_branches.is_empty() {
            return self.or_branches.iter().any(|b| {
                evaluate_view_predicates(
                    &b.view_predicates_without_folder,
                    &b.view_predicate_without_folder_kinds,
                    candidate,
                    diagnostics.as_deref_mut(),
                )
            });
        }
        if self.simple_literal_name {
            return evaluate_simple_literal(self, candidate, diagnostics);
        }
        evaluate_view_predicates(
            &self.view_predicates_without_folder,
            &self.view_predicate_without_folder_kinds,
            candidate,
            diagnostics,
        )
    }
}

fn evaluate_view_predicates(
    predicates: &[ViewPredicate],
    kinds: &[PredicateKind],
    candidate: &CandidateView<'_>,
    mut diagnostics: Option<&mut MatchDiagnostics>,
) -> bool {
    for (idx, pred) in predicates.iter().enumerate() {
        let kind = kinds.get(idx).copied().unwrap_or(PredicateKind::Unknown);
        if let Some(diag) = diagnostics.as_deref_mut() {
            diag.predicate_evaluations += 1;
            if matches!(
                kind,
                PredicateKind::LiteralName | PredicateKind::GlobName | PredicateKind::FolderName
            ) {
                diag.term_evaluations += 1;
            }
        }
        let start = diagnostics.as_ref().map(|_| Instant::now());
        let matched = pred(candidate);
        if let (Some(diag), Some(t0)) = (diagnostics.as_deref_mut(), start) {
            let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
            diag.predicate_dispatch_ms += elapsed;
            match kind {
                PredicateKind::LiteralName => {
                    diag.substring_searches += 1;
                    diag.substring_matching_ms += elapsed;
                }
                PredicateKind::GlobName => {
                    diag.glob_matches += 1;
                    diag.glob_matching_ms += elapsed;
                }
                PredicateKind::FolderName => {
                    diag.substring_searches += 1;
                    diag.folder_matching_ms += elapsed;
                }
                PredicateKind::Extension => {
                    diag.extension_predicates += 1;
                    diag.extension_matching_ms += elapsed;
                }
                PredicateKind::Size
                | PredicateKind::AllocatedSize
                | PredicateKind::Modified
                | PredicateKind::Kind => {
                    diag.metadata_predicates += 1;
                    diag.metadata_matching_ms += elapsed;
                }
                PredicateKind::Unknown => {}
            }
        }
        if !matched {
            if let Some(diag) = diagnostics {
                diag.early_rejects += 1;
            }
            return false;
        }
        if let Some(diag) = diagnostics.as_deref_mut() {
            diag.predicate_matches += 1;
        }
    }
    true
}

fn evaluate_simple_literal(
    query: &Query,
    candidate: &CandidateView<'_>,
    mut diagnostics: Option<&mut MatchDiagnostics>,
) -> bool {
    let Some(needle) = query.simple_literal_needle.as_ref() else {
        return true;
    };
    if let Some(diag) = diagnostics.as_deref_mut() {
        diag.predicate_evaluations += 1;
        diag.term_evaluations += 1;
        diag.substring_searches += 1;
    }
    let start = diagnostics.as_ref().map(|_| Instant::now());
    let matched = needle.contains_u16(candidate.name, candidate.name_is_ascii);
    if let (Some(diag), Some(t0)) = (diagnostics, start) {
        let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
        diag.predicate_dispatch_ms += elapsed;
        diag.substring_matching_ms += elapsed;
        if matched {
            diag.predicate_matches += 1;
        } else {
            diag.early_rejects += 1;
        }
    }
    matched
}

struct RawToken {
    text: String,
    quoted: bool,
    starts_quoted: bool,
}

fn tokenize_rich(text: &str) -> Vec<RawToken> {
    let mut tokens = Vec::with_capacity(8);
    let mut current = String::with_capacity(text.len());
    let mut quoted = false;
    let mut token_had_quotes = false;
    let mut token_starts_quoted = false;
    for ch in text.chars() {
        if ch == '"' {
            if !quoted && current.is_empty() && !token_had_quotes {
                token_starts_quoted = true;
            }
            quoted = !quoted;
            token_had_quotes = true;
            continue;
        }
        if !quoted && ch.is_whitespace() {
            if !current.is_empty() {
                tokens.push(RawToken {
                    text: std::mem::take(&mut current),
                    quoted: token_had_quotes,
                    starts_quoted: token_starts_quoted,
                });
                token_had_quotes = false;
                token_starts_quoted = false;
            }
            continue;
        }
        if !quoted && ch == '|' {
            if !current.is_empty() {
                tokens.push(RawToken {
                    text: std::mem::take(&mut current),
                    quoted: token_had_quotes,
                    starts_quoted: token_starts_quoted,
                });
                token_had_quotes = false;
                token_starts_quoted = false;
            }
            tokens.push(RawToken {
                text: "|".to_string(),
                quoted: false,
                starts_quoted: false,
            });
            continue;
        }
        current.push(ch);
    }
    if !current.is_empty() {
        tokens.push(RawToken {
            text: current,
            quoted: token_had_quotes,
            starts_quoted: token_starts_quoted,
        });
    }
    tokens
}

fn parse_size(text: &str) -> Option<u64> {
    if text.is_empty() {
        return None;
    }
    let bytes = text.as_bytes();
    let mut pos = 0usize;
    let mut int_part = 0u64;
    let mut int_digits = 0usize;
    while pos < bytes.len() && bytes[pos].is_ascii_digit() {
        let digit = u64::from(bytes[pos] - b'0');
        int_part = int_part.checked_mul(10)?.checked_add(digit)?;
        pos += 1;
        int_digits += 1;
    }
    let mut has_fraction = false;
    let mut frac_part = 0.0f64;
    let mut frac_scale = 0.1f64;
    if pos < bytes.len() && bytes[pos] == b'.' {
        pos += 1;
        let mut frac_digits = 0usize;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            frac_part += f64::from(bytes[pos] - b'0') * frac_scale;
            frac_scale *= 0.1;
            pos += 1;
            frac_digits += 1;
        }
        if frac_digits == 0 {
            return None;
        }
        has_fraction = true;
    }
    if int_digits == 0 && !has_fraction {
        return None;
    }
    let unit = text[pos..].to_ascii_lowercase();
    let multiplier = match unit.as_str() {
        "" | "b" => 1u64,
        "k" | "kb" | "kib" => K_KIB,
        "m" | "mb" | "mib" => K_MIB,
        "g" | "gb" | "gib" => K_GIB,
        "t" | "tb" | "tib" => K_TIB,
        _ => return None,
    };
    let whole = int_part.checked_mul(multiplier)?;
    if !has_fraction {
        return Some(whole);
    }
    let extra_f = (frac_part * (multiplier as f64)).round();
    if extra_f < 0.0 || extra_f >= (u64::MAX as f64) {
        return None;
    }
    whole.checked_add(extra_f as u64)
}

fn parse_size_filter(value: &str) -> Option<FilterValue> {
    if value.is_empty() {
        return None;
    }
    match value.to_ascii_lowercase().as_str() {
        "empty" => {
            return Some(FilterValue::Size(SizeFilter {
                op: SizeOp::Equal,
                first: 0,
                second: 0,
            }));
        }
        "tiny" => {
            return Some(FilterValue::Size(SizeFilter {
                op: SizeOp::Range,
                first: 1,
                second: 10 * K_KIB,
            }));
        }
        "small" => {
            return Some(FilterValue::Size(SizeFilter {
                op: SizeOp::Range,
                first: 10 * K_KIB + 1,
                second: 100 * K_KIB,
            }));
        }
        "medium" => {
            return Some(FilterValue::Size(SizeFilter {
                op: SizeOp::Range,
                first: 100 * K_KIB + 1,
                second: K_MIB,
            }));
        }
        "large" => {
            return Some(FilterValue::Size(SizeFilter {
                op: SizeOp::Range,
                first: K_MIB + 1,
                second: 16 * K_MIB,
            }));
        }
        "huge" => {
            return Some(FilterValue::Size(SizeFilter {
                op: SizeOp::Range,
                first: 16 * K_MIB + 1,
                second: 128 * K_MIB,
            }));
        }
        "gigantic" => {
            return Some(FilterValue::Size(SizeFilter {
                op: SizeOp::Greater,
                first: 128 * K_MIB,
                second: 0,
            }));
        }
        _ => {}
    }

    if let Some((a_str, b_str)) = value.split_once("..") {
        let a = parse_size(a_str)?;
        let b = parse_size(b_str)?;
        if a > b {
            return None;
        }
        return Some(FilterValue::Size(SizeFilter {
            op: SizeOp::Range,
            first: a,
            second: b,
        }));
    }

    let (op, rest) = if let Some(r) = value.strip_prefix(">=") {
        (SizeOp::GreaterEqual, r)
    } else if let Some(r) = value.strip_prefix("<=") {
        (SizeOp::LessEqual, r)
    } else if let Some(r) = value.strip_prefix('>') {
        (SizeOp::Greater, r)
    } else if let Some(r) = value.strip_prefix('<') {
        (SizeOp::Less, r)
    } else if let Some(r) = value.strip_prefix('=') {
        (SizeOp::Equal, r)
    } else {
        (SizeOp::Equal, value)
    };
    let size = parse_size(rest)?;
    Some(FilterValue::Size(SizeFilter {
        op,
        first: size,
        second: 0,
    }))
}

/// Parses a `size:` / `ondisk:` filter value into a canonical [`SizeFilter`].
#[must_use]
pub fn parse_size_filter_value(value: &str) -> Option<SizeFilter> {
    match parse_size_filter(value) {
        Some(FilterValue::Size(f)) => Some(f),
        _ => None,
    }
}

/// Evaluates a parsed [`SizeFilter`] against a byte count.
#[must_use]
pub const fn eval_size_filter(filter: SizeFilter, value: u64) -> bool {
    match filter.op {
        SizeOp::Equal => value == filter.first,
        SizeOp::Greater => value > filter.first,
        SizeOp::GreaterEqual => value >= filter.first,
        SizeOp::Less => value < filter.first,
        SizeOp::LessEqual => value <= filter.first,
        SizeOp::Range => value >= filter.first && value <= filter.second,
    }
}

fn shift_local_calendar_days(local_midnight: &SYSTEMTIME, delta_days: i64) -> Option<SYSTEMTIME> {
    let base = win32::system_time_to_filetime(local_midnight)?;
    let shifted_ticks = if delta_days >= 0 {
        let delta = (delta_days as u64).checked_mul(K_FILETIME_TICKS_PER_DAY)?;
        base.checked_add(delta)?
    } else {
        let abs_days = delta_days.unsigned_abs();
        let delta = abs_days.checked_mul(K_FILETIME_TICKS_PER_DAY)?;
        base.checked_sub(delta)?
    };
    let mut shifted = win32::filetime_to_system_time(shifted_ticks)?;
    shifted.wHour = 0;
    shifted.wMinute = 0;
    shifted.wSecond = 0;
    shifted.wMilliseconds = 0;
    Some(shifted)
}

fn parse_day_local_midnight(value: &str) -> Option<SYSTEMTIME> {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    for (idx, &b) in bytes.iter().enumerate() {
        if idx != 4 && idx != 7 && !b.is_ascii_digit() {
            return None;
        }
    }
    let year: u16 = value[0..4].parse().ok()?;
    let month: u16 = value[5..7].parse().ok()?;
    let day: u16 = value[8..10].parse().ok()?;
    let st = SYSTEMTIME {
        wYear: year,
        wMonth: month,
        wDayOfWeek: 0,
        wDay: day,
        wHour: 0,
        wMinute: 0,
        wSecond: 0,
        wMilliseconds: 0,
    };
    // Validate calendar day via Win32.
    let _ = win32::system_time_to_filetime(&st)?;
    Some(st)
}

fn current_local_midnight(now_utc: u64) -> Option<SYSTEMTIME> {
    let mut local_now = win32::utc_filetime_to_local_system_time(now_utc)?;
    local_now.wHour = 0;
    local_now.wMinute = 0;
    local_now.wSecond = 0;
    local_now.wMilliseconds = 0;
    Some(local_now)
}

fn local_day_end_inclusive_utc(local_midnight: &SYSTEMTIME) -> Option<u64> {
    let next_local = shift_local_calendar_days(local_midnight, 1)?;
    let next_utc = win32::local_system_time_to_utc_filetime(&next_local)?;
    next_utc.checked_sub(1)
}

fn parse_range_day_local_midnight(value: &str) -> Option<SYSTEMTIME> {
    match value.to_ascii_lowercase().as_str() {
        "today" => current_local_midnight(win32::current_filetime()),
        "yesterday" => {
            let today = current_local_midnight(win32::current_filetime())?;
            shift_local_calendar_days(&today, -1)
        }
        _ => parse_day_local_midnight(value),
    }
}

fn parse_relative_days_cutoff(digits: &str) -> Option<u64> {
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let days: u64 = digits.parse().ok()?;
    let back = days.saturating_sub(1);
    let back_i64 = i64::try_from(back).ok()?;
    let today = current_local_midnight(win32::current_filetime())?;
    let earliest_local = shift_local_calendar_days(&today, -back_i64)?;
    let earliest_utc = win32::local_system_time_to_utc_filetime(&earliest_local)?;
    earliest_utc.checked_sub(1)
}

fn parse_date_filter(value: &str) -> Option<FilterValue> {
    if value.is_empty() {
        return None;
    }
    let lowered = value.to_ascii_lowercase();
    match lowered.as_str() {
        "today" => {
            let now = win32::current_filetime();
            if let Some(today) = current_local_midnight(now) {
                let start = win32::local_system_time_to_utc_filetime(&today)?;
                let end = local_day_end_inclusive_utc(&today)?;
                if start > end {
                    return None;
                }
                return Some(FilterValue::Date(DateFilter {
                    op: DateOp::Range,
                    first: start,
                    second: end,
                }));
            }
            let day = now - (now % K_FILETIME_TICKS_PER_DAY);
            return Some(FilterValue::Date(DateFilter {
                op: DateOp::Range,
                first: day,
                second: day + K_FILETIME_TICKS_PER_DAY - 1,
            }));
        }
        "yesterday" => {
            let today = current_local_midnight(win32::current_filetime())?;
            let yesterday = shift_local_calendar_days(&today, -1)?;
            let start = win32::local_system_time_to_utc_filetime(&yesterday)?;
            let end = local_day_end_inclusive_utc(&yesterday)?;
            if start > end {
                return None;
            }
            return Some(FilterValue::Date(DateFilter {
                op: DateOp::Range,
                first: start,
                second: end,
            }));
        }
        "last24hours" | "last7days" | "last30days" => {
            let days = match lowered.as_str() {
                "last24hours" => 1u64,
                "last7days" => 7u64,
                _ => 30u64,
            };
            let now = win32::current_filetime();
            let span = days * K_FILETIME_TICKS_PER_DAY;
            let start = now.saturating_sub(span);
            let mut end = now;
            if let Some(today) = current_local_midnight(now)
                && let Some(local_end) = local_day_end_inclusive_utc(&today)
            {
                end = end.max(local_end);
            }
            return Some(FilterValue::Date(DateFilter {
                op: DateOp::Range,
                first: start,
                second: end,
            }));
        }
        "thisweek" | "week" => {
            let today = current_local_midnight(win32::current_filetime())?;
            let start_local = shift_local_calendar_days(&today, -i64::from(today.wDayOfWeek))?;
            let start = win32::local_system_time_to_utc_filetime(&start_local)?;
            let end = local_day_end_inclusive_utc(&today)?;
            if start > end {
                return None;
            }
            return Some(FilterValue::Date(DateFilter {
                op: DateOp::Range,
                first: start,
                second: end,
            }));
        }
        "thismonth" | "month" => {
            let today = current_local_midnight(win32::current_filetime())?;
            let mut month_start = today;
            month_start.wDay = 1;
            let start = win32::local_system_time_to_utc_filetime(&month_start)?;
            let end = local_day_end_inclusive_utc(&today)?;
            if start > end {
                return None;
            }
            return Some(FilterValue::Date(DateFilter {
                op: DateOp::Range,
                first: start,
                second: end,
            }));
        }
        "thisyear" | "year" => {
            let today = current_local_midnight(win32::current_filetime())?;
            let mut year_start = today;
            year_start.wMonth = 1;
            year_start.wDay = 1;
            let start = win32::local_system_time_to_utc_filetime(&year_start)?;
            let end = local_day_end_inclusive_utc(&today)?;
            if start > end {
                return None;
            }
            return Some(FilterValue::Date(DateFilter {
                op: DateOp::Range,
                first: start,
                second: end,
            }));
        }
        _ => {}
    }

    if let Some((first_str, second_str)) = value.split_once("..") {
        let first_local = parse_range_day_local_midnight(first_str)?;
        let second_local = parse_range_day_local_midnight(second_str)?;
        let first_utc = win32::local_system_time_to_utc_filetime(&first_local)?;
        let second_end = local_day_end_inclusive_utc(&second_local)?;
        if first_utc > second_end {
            return None;
        }
        return Some(FilterValue::Date(DateFilter {
            op: DateOp::Range,
            first: first_utc,
            second: second_end,
        }));
    }

    if let Some(rest) = value.strip_prefix('>')
        && let Some(digits) = rest.strip_suffix(['d', 'D'])
    {
        let cutoff = parse_relative_days_cutoff(digits)?;
        return Some(FilterValue::Date(DateFilter {
            op: DateOp::GreaterThan,
            first: cutoff,
            second: 0,
        }));
    }
    if let Some(rest) = value.strip_prefix('<')
        && let Some(digits) = rest.strip_suffix(['d', 'D'])
    {
        let cutoff = parse_relative_days_cutoff(digits)?;
        return Some(FilterValue::Date(DateFilter {
            op: DateOp::LessThan,
            first: cutoff,
            second: 0,
        }));
    }
    if let Some(rest) = value.strip_prefix(">=") {
        let day = parse_day_local_midnight(rest)?;
        let start = win32::local_system_time_to_utc_filetime(&day)?;
        let cutoff = start.checked_sub(1)?;
        return Some(FilterValue::Date(DateFilter {
            op: DateOp::GreaterThan,
            first: cutoff,
            second: 0,
        }));
    }
    if let Some(rest) = value.strip_prefix('>') {
        let day = parse_day_local_midnight(rest)?;
        let end = local_day_end_inclusive_utc(&day)?;
        return Some(FilterValue::Date(DateFilter {
            op: DateOp::GreaterThan,
            first: end,
            second: 0,
        }));
    }
    if let Some(rest) = value.strip_prefix("<=") {
        let day = parse_day_local_midnight(rest)?;
        let end = local_day_end_inclusive_utc(&day)?;
        let cutoff = end.checked_add(1)?;
        return Some(FilterValue::Date(DateFilter {
            op: DateOp::LessThan,
            first: cutoff,
            second: 0,
        }));
    }
    if let Some(rest) = value.strip_prefix('<') {
        let day = parse_day_local_midnight(rest)?;
        let start = win32::local_system_time_to_utc_filetime(&day)?;
        return Some(FilterValue::Date(DateFilter {
            op: DateOp::LessThan,
            first: start,
            second: 0,
        }));
    }
    let day = parse_day_local_midnight(value)?;
    let start = win32::local_system_time_to_utc_filetime(&day)?;
    let end = local_day_end_inclusive_utc(&day)?;
    if start > end {
        return None;
    }
    Some(FilterValue::Date(DateFilter {
        op: DateOp::EqualDay,
        first: start,
        second: end,
    }))
}

/// Parses a `modified:` / `dm:` / `date:` / `created:` filter value into a canonical [`DateFilter`].
#[must_use]
pub fn parse_date_filter_value(value: &str) -> Option<DateFilter> {
    match parse_date_filter(value) {
        Some(FilterValue::Date(f)) => Some(f),
        _ => None,
    }
}

/// Evaluates a parsed [`DateFilter`] against a UTC Windows `FILETIME` timestamp.
#[must_use]
pub const fn eval_date_filter(filter: DateFilter, timestamp: u64) -> bool {
    match filter.op {
        DateOp::GreaterThan => timestamp > filter.first,
        DateOp::LessThan => timestamp < filter.first,
        DateOp::EqualDay | DateOp::Range => timestamp >= filter.first && timestamp <= filter.second,
    }
}

/// Splits a `ext:` value (e.g. `rs;toml`, `*.png,*.jpg`) into cleaned extension strings.
#[must_use]
pub fn split_extensions(raw: &str) -> Vec<String> {
    let mut exts = Vec::new();
    for part in raw.split([';', ',']) {
        let mut s = part.trim();
        if let Some(stripped) = s.strip_prefix("*.") {
            s = stripped;
        }
        s = s.trim_start_matches('.');
        if !s.is_empty() {
            exts.push(s.to_string());
        }
    }
    exts
}

fn normalize_path_separators(value: &str) -> String {
    value.replace('/', "\\")
}

fn build_full_path(folder: &str, name: &str) -> String {
    let mut combined = String::with_capacity(folder.len() + 1 + name.len());
    combined.push_str(folder);
    if !combined.is_empty() && !combined.ends_with(['\\', '/']) {
        combined.push('\\');
    }
    combined.push_str(name);
    combined
}

fn build_full_path_u16(folder: &str, name: &[u16]) -> String {
    let decoded = String::from_utf16_lossy(name);
    build_full_path(folder, &decoded)
}

fn extract_glob_literal_runs(pattern: &str) -> Vec<&str> {
    pattern
        .split(['*', '?'])
        .filter(|run| !run.is_empty())
        .collect()
}

fn make_optional_name_predicates(term: &str) -> (Predicate, ViewPredicate) {
    if term.contains(['*', '?']) {
        let pattern = term.to_string();
        let pattern_u16: Vec<u16> = term.encode_utf16().collect();
        let p: Predicate = Arc::new(move |c| glob_matches(&c.name, &pattern));
        let vp: ViewPredicate = Arc::new(move |c| glob_matches_u16(c.name, &pattern_u16));
        return (p, vp);
    }
    let needle = AsciiFoldNeedle::new(term);
    let needle_v = needle.clone();
    let p: Predicate = Arc::new(move |c| needle.contains(&c.name));
    let vp: ViewPredicate = Arc::new(move |c| needle_v.contains_u16(c.name, c.name_is_ascii));
    (p, vp)
}

fn fold_ascii_to_u16_vec(text: &str) -> Vec<u16> {
    let units: Vec<u16> = text.encode_utf16().collect();
    fold_ascii_u16(&units)
}

fn record_literal_name_term(query: &mut Query, term: &str, negated: bool, has_or: bool) {
    if negated || term.is_empty() {
        return;
    }
    if query.primary_term.is_empty() {
        query.primary_term = term.to_string();
    }
    query.highlight_terms.push(term.to_string());
    if !has_or && term.is_ascii() {
        query
            .folded_ascii_literal_terms
            .push(fold_ascii_to_u16_vec(term));
    }
}

fn record_glob_name_term(query: &mut Query, pattern: &str, negated: bool, has_or: bool) {
    if negated || pattern.is_empty() {
        return;
    }
    let runs = extract_glob_literal_runs(pattern);
    let mut best_primary = "";
    for run in runs {
        if run == "." {
            continue;
        }
        query.highlight_terms.push(run.to_string());
        if !has_or && run.len() >= 3 && run.is_ascii() {
            query
                .folded_ascii_literal_terms
                .push(fold_ascii_to_u16_vec(run));
        }
        let run_dot = run.starts_with('.');
        let best_dot = best_primary.starts_with('.');
        if best_primary.is_empty()
            || (!run_dot && best_dot)
            || (run_dot == best_dot && run.len() > best_primary.len())
        {
            best_primary = run;
        }
    }
    if query.primary_term.is_empty() && !best_primary.is_empty() {
        query.primary_term = best_primary.to_string();
    }
}

/// Normalizes a `kind:` alias (`doc`, `pic`, `zip`, `exe`, `dir`, etc.) to its canonical name.
#[must_use]
pub fn normalize_kind_name(raw: &str) -> Option<&'static str> {
    match raw.to_ascii_lowercase().as_str() {
        "doc" | "document" => Some("document"),
        "pic" | "image" => Some("image"),
        "video" => Some("video"),
        "audio" => Some("audio"),
        "zip" | "archive" => Some("archive"),
        "code" => Some("code"),
        "exe" | "executable" => Some("executable"),
        "dir" | "folder" => Some("folder"),
        "file" => Some("file"),
        _ => None,
    }
}

fn normalize_kind_alias(raw: &str) -> String {
    match raw.to_ascii_lowercase().as_str() {
        "doc" => "document".to_string(),
        "pic" => "image".to_string(),
        "zip" => "archive".to_string(),
        "exe" => "executable".to_string(),
        "dir" => "folder".to_string(),
        other => other.to_string(),
    }
}

macro_rules! u16_ext_lit {
    ($s:literal) => {{
        const BYTES: &[u8] = $s.as_bytes();
        const LEN: usize = BYTES.len();
        const ARR: [u16; LEN] = {
            let mut out = [0u16; LEN];
            let mut i = 0;
            while i < LEN {
                out[i] = BYTES[i] as u16;
                i += 1;
            }
            out
        };
        &ARR as &[u16]
    }};
}

const IMAGE_EXTS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "bmp", "webp", "svg", "ico", "tif", "tiff", "heic", "heif",
    "avif", "jfif", "psd", "raw", "dng",
];
const IMAGE_EXTS_U16: &[&[u16]] = &[
    u16_ext_lit!("png"),
    u16_ext_lit!("jpg"),
    u16_ext_lit!("jpeg"),
    u16_ext_lit!("gif"),
    u16_ext_lit!("bmp"),
    u16_ext_lit!("webp"),
    u16_ext_lit!("svg"),
    u16_ext_lit!("ico"),
    u16_ext_lit!("tif"),
    u16_ext_lit!("tiff"),
    u16_ext_lit!("heic"),
    u16_ext_lit!("heif"),
    u16_ext_lit!("avif"),
    u16_ext_lit!("jfif"),
    u16_ext_lit!("psd"),
    u16_ext_lit!("raw"),
    u16_ext_lit!("dng"),
];
const DOC_EXTS: &[&str] = &[
    "pdf", "doc", "docx", "txt", "md", "rtf", "odt", "xls", "xlsx", "csv", "ppt", "pptx",
];
const DOC_EXTS_U16: &[&[u16]] = &[
    u16_ext_lit!("pdf"),
    u16_ext_lit!("doc"),
    u16_ext_lit!("docx"),
    u16_ext_lit!("txt"),
    u16_ext_lit!("md"),
    u16_ext_lit!("rtf"),
    u16_ext_lit!("odt"),
    u16_ext_lit!("xls"),
    u16_ext_lit!("xlsx"),
    u16_ext_lit!("csv"),
    u16_ext_lit!("ppt"),
    u16_ext_lit!("pptx"),
];
const VIDEO_EXTS: &[&str] = &[
    "mp4", "mkv", "avi", "mov", "wmv", "webm", "m4v", "flv", "ts",
];
const VIDEO_EXTS_U16: &[&[u16]] = &[
    u16_ext_lit!("mp4"),
    u16_ext_lit!("mkv"),
    u16_ext_lit!("avi"),
    u16_ext_lit!("mov"),
    u16_ext_lit!("wmv"),
    u16_ext_lit!("webm"),
    u16_ext_lit!("m4v"),
    u16_ext_lit!("flv"),
    u16_ext_lit!("ts"),
];
const AUDIO_EXTS: &[&str] = &["mp3", "wav", "flac", "aac", "ogg", "m4a", "wma", "opus"];
const AUDIO_EXTS_U16: &[&[u16]] = &[
    u16_ext_lit!("mp3"),
    u16_ext_lit!("wav"),
    u16_ext_lit!("flac"),
    u16_ext_lit!("aac"),
    u16_ext_lit!("ogg"),
    u16_ext_lit!("m4a"),
    u16_ext_lit!("wma"),
    u16_ext_lit!("opus"),
];
const ARCHIVE_EXTS: &[&str] = &[
    "zip", "7z", "rar", "tar", "gz", "bz2", "xz", "zst", "cab", "iso",
];
const ARCHIVE_EXTS_U16: &[&[u16]] = &[
    u16_ext_lit!("zip"),
    u16_ext_lit!("7z"),
    u16_ext_lit!("rar"),
    u16_ext_lit!("tar"),
    u16_ext_lit!("gz"),
    u16_ext_lit!("bz2"),
    u16_ext_lit!("xz"),
    u16_ext_lit!("zst"),
    u16_ext_lit!("cab"),
    u16_ext_lit!("iso"),
];
const CODE_EXTS: &[&str] = &[
    "cpp", "c", "h", "hpp", "cs", "py", "js", "ts", "tsx", "jsx", "rs", "go", "java", "kt", "rb",
    "php", "html", "css", "scss", "json", "xml", "yaml", "yml", "toml", "sql", "ps1", "sh",
    "cmake",
];
const CODE_EXTS_U16: &[&[u16]] = &[
    u16_ext_lit!("cpp"),
    u16_ext_lit!("c"),
    u16_ext_lit!("h"),
    u16_ext_lit!("hpp"),
    u16_ext_lit!("cs"),
    u16_ext_lit!("py"),
    u16_ext_lit!("js"),
    u16_ext_lit!("ts"),
    u16_ext_lit!("tsx"),
    u16_ext_lit!("jsx"),
    u16_ext_lit!("rs"),
    u16_ext_lit!("go"),
    u16_ext_lit!("java"),
    u16_ext_lit!("kt"),
    u16_ext_lit!("rb"),
    u16_ext_lit!("php"),
    u16_ext_lit!("html"),
    u16_ext_lit!("css"),
    u16_ext_lit!("scss"),
    u16_ext_lit!("json"),
    u16_ext_lit!("xml"),
    u16_ext_lit!("yaml"),
    u16_ext_lit!("yml"),
    u16_ext_lit!("toml"),
    u16_ext_lit!("sql"),
    u16_ext_lit!("ps1"),
    u16_ext_lit!("sh"),
    u16_ext_lit!("cmake"),
];
const EXE_EXTS: &[&str] = &["exe", "msi", "dll", "bat", "cmd", "com", "ps1"];
const EXE_EXTS_U16: &[&[u16]] = &[
    u16_ext_lit!("exe"),
    u16_ext_lit!("msi"),
    u16_ext_lit!("dll"),
    u16_ext_lit!("bat"),
    u16_ext_lit!("cmd"),
    u16_ext_lit!("com"),
    u16_ext_lit!("ps1"),
];

/// Returns the canonical lowercase ASCII extensions for a normalized `kind:` category
/// (`"image"`, `"document"`, `"video"`, `"audio"`, `"archive"`, `"code"`, `"executable"`).
#[must_use]
pub fn kind_extensions_for(canonical_kind: &str) -> Option<&'static [&'static str]> {
    match canonical_kind {
        "image" => Some(IMAGE_EXTS),
        "document" => Some(DOC_EXTS),
        "video" => Some(VIDEO_EXTS),
        "audio" => Some(AUDIO_EXTS),
        "archive" => Some(ARCHIVE_EXTS),
        "code" => Some(CODE_EXTS),
        "executable" => Some(EXE_EXTS),
        _ => None,
    }
}

/// Compiled case-insensitive regex matcher that evaluates UTF-8 byte slices directly
/// without UTF-16 decoding or per-record `String` allocation.
///
/// For pure-ASCII regex patterns without Unicode property/escape syntax, uses a fast
/// ASCII-only `regex::bytes::Regex` (`unicode(false)`) on ASCII filenames and lazily
/// compiles the full Unicode matcher only if a non-ASCII filename is encountered.
#[derive(Clone, Debug)]
pub struct CompiledRegexFilter {
    pattern: String,
    ascii_fast: Option<regex::bytes::Regex>,
    unicode_re: Arc<OnceLock<Option<regex::bytes::Regex>>>,
}

impl CompiledRegexFilter {
    /// Compiles a `regex:` filter pattern using the exact same bounds and case-insensitive
    /// semantics as [`FilterRegistry::with_defaults`].
    #[must_use]
    pub fn compile(pattern: &str) -> Option<Self> {
        if pattern.is_empty() || pattern.encode_utf16().count() > 256 {
            return None;
        }
        let pure_ascii_pattern = pattern.is_ascii()
            && !pattern.contains("\\x")
            && !pattern.contains("\\u")
            && !pattern.contains("\\p")
            && !pattern.contains("\\P")
            && !pattern.contains("(?");

        if pure_ascii_pattern {
            let ascii_re = regex::bytes::RegexBuilder::new(pattern)
                .case_insensitive(true)
                .unicode(false)
                .build()
                .ok()?;
            return Some(Self {
                pattern: pattern.to_owned(),
                ascii_fast: Some(ascii_re),
                unicode_re: Arc::new(OnceLock::new()),
            });
        }

        RegexBuilder::new(pattern)
            .case_insensitive(true)
            .build()
            .ok()?;
        let bytes_re = regex::bytes::RegexBuilder::new(pattern)
            .case_insensitive(true)
            .build()
            .ok()?;
        let cell = OnceLock::new();
        let _ = cell.set(Some(bytes_re));
        Some(Self {
            pattern: pattern.to_owned(),
            ascii_fast: None,
            unicode_re: Arc::new(cell),
        })
    }

    /// Creates a thread-private matcher instance with its own internal regex cache pool so
    /// parallel search workers never contend on shared `regex` pool atomics/locks.
    #[must_use]
    pub fn clone_for_worker(&self) -> Self {
        if self.ascii_fast.is_some() {
            let ascii_re = regex::bytes::RegexBuilder::new(&self.pattern)
                .case_insensitive(true)
                .unicode(false)
                .build()
                .ok();
            return Self {
                pattern: self.pattern.clone(),
                ascii_fast: ascii_re,
                unicode_re: Arc::new(OnceLock::new()),
            };
        }
        let unicode_re = regex::bytes::RegexBuilder::new(&self.pattern)
            .case_insensitive(true)
            .build()
            .ok();
        let cell = OnceLock::new();
        let _ = cell.set(unicode_re);
        Self {
            pattern: self.pattern.clone(),
            ascii_fast: None,
            unicode_re: Arc::new(cell),
        }
    }

    #[inline]
    #[must_use]
    pub fn is_match_bytes(&self, utf8_bytes: &[u8], name_is_ascii: bool) -> bool {
        if name_is_ascii && let Some(ref re) = self.ascii_fast {
            return re.is_match(utf8_bytes);
        }
        let re = self.unicode_re.get_or_init(|| {
            regex::bytes::RegexBuilder::new(&self.pattern)
                .case_insensitive(true)
                .build()
                .ok()
        });
        re.as_ref().is_some_and(|r| r.is_match(utf8_bytes))
    }
}

fn kind_extensions(kind: &str) -> &'static [&'static str] {
    match kind {
        "image" => IMAGE_EXTS,
        "document" => DOC_EXTS,
        "video" => VIDEO_EXTS,
        "audio" => AUDIO_EXTS,
        "archive" => ARCHIVE_EXTS,
        "code" => CODE_EXTS,
        _ => EXE_EXTS,
    }
}

fn kind_extensions_u16(kind: &str) -> &'static [&'static [u16]] {
    match kind {
        "image" => IMAGE_EXTS_U16,
        "document" => DOC_EXTS_U16,
        "video" => VIDEO_EXTS_U16,
        "audio" => AUDIO_EXTS_U16,
        "archive" => ARCHIVE_EXTS_U16,
        "code" => CODE_EXTS_U16,
        _ => EXE_EXTS_U16,
    }
}

fn matches_kind(kind: &str, name: &str, is_directory: bool) -> bool {
    if kind == "folder" {
        return is_directory;
    }
    if kind == "file" {
        return !is_directory;
    }
    if is_directory {
        return false;
    }
    let Some(dot) = name.rfind('.') else {
        return false;
    };
    let ext_slice = &name[dot + 1..];
    kind_extensions(kind)
        .iter()
        .any(|ext| ordinal_equal(ext_slice, ext))
}

fn matches_kind_u16(kind: &str, name: &[u16], is_directory: bool) -> bool {
    if kind == "folder" {
        return is_directory;
    }
    if kind == "file" {
        return !is_directory;
    }
    if is_directory {
        return false;
    }
    let Some(dot) = name.iter().rposition(|&u| u == b'.' as u16) else {
        return false;
    };
    let ext_slice = &name[dot + 1..];
    kind_extensions_u16(kind)
        .iter()
        .any(|&ext| ordinal_equal_u16(ext_slice, ext))
}

fn matches_full_path(folder: &str, name: &str, needle: &AsciiFoldNeedle) -> bool {
    if needle.contains(folder) || needle.contains(name) {
        return true;
    }
    needle.contains(&build_full_path(folder, name))
}

fn matches_full_path_u16(folder: &str, name: &[u16], needle: &AsciiFoldNeedle) -> bool {
    if needle.contains(folder) {
        return true;
    }
    needle.contains(&build_full_path_u16(folder, name))
}

fn is_drive_prefixed_token(token: &str) -> bool {
    let b = token.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

fn is_bare_drive_token(token: &str) -> bool {
    let b = token.as_bytes();
    b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

fn normalize_path_glob_pattern(normalized_path: &str) -> String {
    if !normalized_path.starts_with('*') && !is_drive_prefixed_token(normalized_path) {
        format!("*{normalized_path}")
    } else {
        normalized_path.to_string()
    }
}

fn is_category_macro_key(normalized_key: &str) -> bool {
    matches!(
        normalized_key,
        "video"
            | "pic"
            | "image"
            | "audio"
            | "doc"
            | "code"
            | "zip"
            | "archive"
            | "exe"
            | "file"
            | "dir"
    )
}

fn build_default_registry() -> FilterRegistry {
    let mut defaults = FilterRegistry::new();

    defaults.register(
        "ext",
        FilterDefinition {
            parse_value: Arc::new(|v| {
                if split_extensions(v).is_empty() {
                    None
                } else {
                    Some(FilterValue::Text(v.to_string()))
                }
            }),
            make_predicate: Arc::new(|v| {
                let FilterValue::Text(raw) = v else {
                    return Arc::new(|_| false);
                };
                let exts = split_extensions(raw);
                Arc::new(move |c| exts.iter().any(|ext| has_ordinal_extension(&c.name, ext)))
            }),
            make_view_predicate: Some(Arc::new(|v| {
                let FilterValue::Text(raw) = v else {
                    return Arc::new(|_| false);
                };
                let exts_u16: Vec<Vec<u16>> = split_extensions(raw)
                    .into_iter()
                    .map(|e| e.encode_utf16().collect())
                    .collect();
                Arc::new(move |c| {
                    exts_u16
                        .iter()
                        .any(|ext| has_ordinal_extension_u16(c.name, ext))
                })
            })),
        },
    );

    defaults.register(
        "name",
        FilterDefinition {
            parse_value: Arc::new(|v| {
                if v.is_empty() {
                    None
                } else {
                    Some(FilterValue::Text(v.to_string()))
                }
            }),
            make_predicate: Arc::new(|v| {
                let FilterValue::Text(raw) = v else {
                    return Arc::new(|_| false);
                };
                let needle = AsciiFoldNeedle::new(raw);
                Arc::new(move |c| needle.contains(&c.name))
            }),
            make_view_predicate: Some(Arc::new(|v| {
                let FilterValue::Text(raw) = v else {
                    return Arc::new(|_| false);
                };
                let needle = AsciiFoldNeedle::new(raw);
                Arc::new(move |c| needle.contains_u16(c.name, c.name_is_ascii))
            })),
        },
    );

    defaults.register(
        "folder",
        FilterDefinition {
            parse_value: Arc::new(|v| Some(FilterValue::Text(normalize_path_separators(v)))),
            make_predicate: Arc::new(|v| {
                let FilterValue::Text(text) = v else {
                    return Arc::new(|_| false);
                };
                if text.is_empty() {
                    return Arc::new(|c| c.is_directory);
                }
                let needle = AsciiFoldNeedle::new(text);
                Arc::new(move |c| {
                    needle.contains(&c.folder) || (c.is_directory && needle.contains(&c.name))
                })
            }),
            make_view_predicate: Some(Arc::new(|v| {
                let FilterValue::Text(text) = v else {
                    return Arc::new(|_| false);
                };
                if text.is_empty() {
                    return Arc::new(|c| c.is_directory);
                }
                let needle = AsciiFoldNeedle::new(text);
                Arc::new(move |c| {
                    needle.contains(c.folder)
                        || (c.is_directory && needle.contains_u16(c.name, c.name_is_ascii))
                })
            })),
        },
    );

    defaults.register(
        "dir",
        FilterDefinition {
            parse_value: Arc::new(|v| Some(FilterValue::Text(v.to_string()))),
            make_predicate: Arc::new(|v| {
                let FilterValue::Text(text) = v else {
                    return Arc::new(|_| false);
                };
                if text.is_empty() {
                    return Arc::new(|c| c.is_directory);
                }
                let (name_pred, _) = make_optional_name_predicates(text);
                Arc::new(move |c| c.is_directory && name_pred(c))
            }),
            make_view_predicate: Some(Arc::new(|v| {
                let FilterValue::Text(text) = v else {
                    return Arc::new(|_| false);
                };
                if text.is_empty() {
                    return Arc::new(|c| c.is_directory);
                }
                let (_, name_view_pred) = make_optional_name_predicates(text);
                Arc::new(move |c| c.is_directory && name_view_pred(c))
            })),
        },
    );

    defaults.register(
        "file",
        FilterDefinition {
            parse_value: Arc::new(|v| Some(FilterValue::Text(v.to_string()))),
            make_predicate: Arc::new(|v| {
                let FilterValue::Text(text) = v else {
                    return Arc::new(|_| false);
                };
                if text.is_empty() {
                    return Arc::new(|c| !c.is_directory);
                }
                let (name_pred, _) = make_optional_name_predicates(text);
                Arc::new(move |c| !c.is_directory && name_pred(c))
            }),
            make_view_predicate: Some(Arc::new(|v| {
                let FilterValue::Text(text) = v else {
                    return Arc::new(|_| false);
                };
                if text.is_empty() {
                    return Arc::new(|c| !c.is_directory);
                }
                let (_, name_view_pred) = make_optional_name_predicates(text);
                Arc::new(move |c| !c.is_directory && name_view_pred(c))
            })),
        },
    );

    defaults.register(
        "path",
        FilterDefinition {
            parse_value: Arc::new(|v| {
                if v.is_empty() {
                    None
                } else {
                    Some(FilterValue::Text(normalize_path_separators(v)))
                }
            }),
            make_predicate: Arc::new(|v| {
                let FilterValue::Text(text) = v else {
                    return Arc::new(|_| false);
                };
                if text.contains(['*', '?']) {
                    let pattern = normalize_path_glob_pattern(text);
                    return Arc::new(move |c| {
                        glob_matches(&build_full_path(&c.folder, &c.name), &pattern)
                    });
                }
                let needle = AsciiFoldNeedle::new(text);
                Arc::new(move |c| matches_full_path(&c.folder, &c.name, &needle))
            }),
            make_view_predicate: Some(Arc::new(|v| {
                let FilterValue::Text(text) = v else {
                    return Arc::new(|_| false);
                };
                if text.contains(['*', '?']) {
                    let pattern = normalize_path_glob_pattern(text);
                    return Arc::new(move |c| {
                        glob_matches(&build_full_path_u16(c.folder, c.name), &pattern)
                    });
                }
                let needle = AsciiFoldNeedle::new(text);
                Arc::new(move |c| matches_full_path_u16(c.folder, c.name, &needle))
            })),
        },
    );

    defaults.register(
        "size",
        FilterDefinition {
            parse_value: Arc::new(parse_size_filter),
            make_predicate: Arc::new(|v| {
                let FilterValue::Size(filter) = *v else {
                    return Arc::new(|_| false);
                };
                Arc::new(move |c| eval_size_filter(filter, c.size_bytes))
            }),
            make_view_predicate: Some(Arc::new(|v| {
                let FilterValue::Size(filter) = *v else {
                    return Arc::new(|_| false);
                };
                Arc::new(move |c| eval_size_filter(filter, c.size_bytes))
            })),
        },
    );

    let alloc_def = FilterDefinition {
        parse_value: Arc::new(parse_size_filter),
        make_predicate: Arc::new(|v| {
            let FilterValue::Size(filter) = *v else {
                return Arc::new(|_| false);
            };
            Arc::new(move |c| {
                c.allocated_size_known && eval_size_filter(filter, c.allocated_size_bytes)
            })
        }),
        make_view_predicate: Some(Arc::new(|v| {
            let FilterValue::Size(filter) = *v else {
                return Arc::new(|_| false);
            };
            Arc::new(move |c| {
                c.allocated_size_known && eval_size_filter(filter, c.allocated_size_bytes)
            })
        })),
    };
    defaults.register("ondisk", alloc_def.clone());
    defaults.register("allocated", alloc_def);

    let modified_def = FilterDefinition {
        parse_value: Arc::new(parse_date_filter),
        make_predicate: Arc::new(|v| {
            let FilterValue::Date(filter) = *v else {
                return Arc::new(|_| false);
            };
            Arc::new(move |c| eval_date_filter(filter, c.modified_time))
        }),
        make_view_predicate: Some(Arc::new(|v| {
            let FilterValue::Date(filter) = *v else {
                return Arc::new(|_| false);
            };
            Arc::new(move |c| eval_date_filter(filter, c.modified_time))
        })),
    };
    defaults.register("modified", modified_def.clone());
    defaults.register("dm", modified_def.clone());
    defaults.register("date", modified_def);

    defaults.register(
        "created",
        FilterDefinition {
            parse_value: Arc::new(parse_date_filter),
            make_predicate: Arc::new(|v| {
                let FilterValue::Date(filter) = *v else {
                    return Arc::new(|_| false);
                };
                Arc::new(move |c| eval_date_filter(filter, c.created_time))
            }),
            make_view_predicate: Some(Arc::new(|v| {
                let FilterValue::Date(filter) = *v else {
                    return Arc::new(|_| false);
                };
                Arc::new(move |c| eval_date_filter(filter, c.created_time))
            })),
        },
    );

    defaults.register(
        "is",
        FilterDefinition {
            parse_value: Arc::new(|v| {
                let lower = v.to_ascii_lowercase();
                if matches!(lower.as_str(), "folder" | "dir" | "file" | "empty") {
                    Some(FilterValue::Text(lower))
                } else {
                    None
                }
            }),
            make_predicate: Arc::new(|v| {
                let FilterValue::Text(k) = v else {
                    return Arc::new(|_| false);
                };
                let k = k.clone();
                Arc::new(move |c| match k.as_str() {
                    "folder" | "dir" => c.is_directory,
                    "file" => !c.is_directory,
                    "empty" => !c.is_directory && c.size_bytes == 0,
                    _ => false,
                })
            }),
            make_view_predicate: Some(Arc::new(|v| {
                let FilterValue::Text(k) = v else {
                    return Arc::new(|_| false);
                };
                let k = k.clone();
                Arc::new(move |c| match k.as_str() {
                    "folder" | "dir" => c.is_directory,
                    "file" => !c.is_directory,
                    "empty" => !c.is_directory && c.size_bytes == 0,
                    _ => false,
                })
            })),
        },
    );

    defaults.register(
        "regex",
        FilterDefinition {
            parse_value: Arc::new(|v| {
                if v.is_empty() || v.encode_utf16().count() > 256 {
                    return None;
                }
                RegexBuilder::new(v).case_insensitive(true).build().ok()?;
                Some(FilterValue::Text(v.to_string()))
            }),
            make_predicate: Arc::new(|v| {
                let FilterValue::Text(pat) = v else {
                    return Arc::new(|_| false);
                };
                let Ok(compiled) = RegexBuilder::new(pat).case_insensitive(true).build() else {
                    return Arc::new(|_| false);
                };
                Arc::new(move |c| compiled.is_match(&c.name))
            }),
            make_view_predicate: Some(Arc::new(|v| {
                let FilterValue::Text(pat) = v else {
                    return Arc::new(|_| false);
                };
                let Ok(compiled) = RegexBuilder::new(pat).case_insensitive(true).build() else {
                    return Arc::new(|_| false);
                };
                Arc::new(move |c| {
                    let name = String::from_utf16_lossy(c.name);
                    compiled.is_match(&name)
                })
            })),
        },
    );

    defaults.register(
        "kind",
        FilterDefinition {
            parse_value: Arc::new(|v| {
                let x = normalize_kind_alias(v);
                if matches!(
                    x.as_str(),
                    "document"
                        | "image"
                        | "video"
                        | "audio"
                        | "archive"
                        | "code"
                        | "executable"
                        | "folder"
                        | "file"
                ) {
                    Some(FilterValue::Text(x))
                } else {
                    None
                }
            }),
            make_predicate: Arc::new(|v| {
                let FilterValue::Text(k) = v else {
                    return Arc::new(|_| false);
                };
                let k = k.clone();
                Arc::new(move |c| matches_kind(&k, &c.name, c.is_directory))
            }),
            make_view_predicate: Some(Arc::new(|v| {
                let FilterValue::Text(k) = v else {
                    return Arc::new(|_| false);
                };
                let k = k.clone();
                Arc::new(move |c| matches_kind_u16(&k, c.name, c.is_directory))
            })),
        },
    );

    let mut register_macro = |alias: &str, canonical_kind: &'static str| {
        defaults.register(
            alias,
            FilterDefinition {
                parse_value: Arc::new(|v| Some(FilterValue::Text(v.to_string()))),
                make_predicate: Arc::new(move |v| {
                    let FilterValue::Text(term) = v else {
                        return Arc::new(|_| false);
                    };
                    if term.is_empty() {
                        return Arc::new(move |c| {
                            matches_kind(canonical_kind, &c.name, c.is_directory)
                        });
                    }
                    let (name_pred, _) = make_optional_name_predicates(term);
                    Arc::new(move |c| {
                        matches_kind(canonical_kind, &c.name, c.is_directory) && name_pred(c)
                    })
                }),
                make_view_predicate: Some(Arc::new(move |v| {
                    let FilterValue::Text(term) = v else {
                        return Arc::new(|_| false);
                    };
                    if term.is_empty() {
                        return Arc::new(move |c| {
                            matches_kind_u16(canonical_kind, c.name, c.is_directory)
                        });
                    }
                    let (_, name_view_pred) = make_optional_name_predicates(term);
                    Arc::new(move |c| {
                        matches_kind_u16(canonical_kind, c.name, c.is_directory)
                            && name_view_pred(c)
                    })
                })),
            },
        );
    };

    register_macro("video", "video");
    register_macro("pic", "image");
    register_macro("image", "image");
    register_macro("audio", "audio");
    register_macro("doc", "document");
    register_macro("code", "code");
    register_macro("zip", "archive");
    register_macro("archive", "archive");
    register_macro("exe", "executable");

    defaults
}

struct PredicateTarget<'a> {
    query: &'a mut Query,
    branch: &'a mut QueryBranch,
    has_or: bool,
    has_negation: &'a mut bool,
}

struct PredicateMeta {
    requires_folder: bool,
    kind: PredicateKind,
    negated: bool,
}

fn add_query_predicate(
    target: &mut PredicateTarget<'_>,
    mut predicate: Predicate,
    mut view_predicate: Option<ViewPredicate>,
    meta: PredicateMeta,
) {
    if meta.negated {
        *target.has_negation = true;
        let orig = predicate;
        predicate = Arc::new(move |c| !orig(c));
        if let Some(orig_view) = view_predicate {
            view_predicate = Some(Arc::new(move |c| !orig_view(c)));
        }
    }
    if meta.requires_folder {
        target.query.requires_folder = true;
    }
    if target.has_or {
        target.branch.predicates.push(predicate.clone());
        if !meta.requires_folder {
            target.branch.predicates_without_folder.push(predicate);
        }
        match view_predicate {
            None => target.query.view_compatible = false,
            Some(vp) => {
                target.branch.view_predicates.push(vp.clone());
                target.branch.view_predicate_kinds.push(meta.kind);
                if !meta.requires_folder {
                    target.branch.view_predicates_without_folder.push(vp);
                    target
                        .branch
                        .view_predicate_without_folder_kinds
                        .push(meta.kind);
                }
            }
        }
    } else {
        target.query.predicates.push(predicate.clone());
        if !meta.requires_folder {
            target.query.predicates_without_folder.push(predicate);
        }
        match view_predicate {
            None => target.query.view_compatible = false,
            Some(vp) => {
                target.query.view_predicates.push(vp.clone());
                target.query.view_predicate_kinds.push(meta.kind);
                if !meta.requires_folder {
                    target.query.view_predicates_without_folder.push(vp);
                    target
                        .query
                        .view_predicate_without_folder_kinds
                        .push(meta.kind);
                }
            }
        }
    }
}

/// Parses a search query string into a compiled [`Query`] with owned and view predicates.
#[must_use]
pub fn parse_query(text: &str, registry: &FilterRegistry) -> Query {
    let mut query = Query::default();
    let raw_tokens = tokenize_rich(text);

    let mut branches: Vec<Vec<RawToken>> = vec![Vec::new()];
    for rt in raw_tokens {
        if !rt.quoted && (rt.text == "|" || rt.text == "OR") {
            if !branches.last().is_none_or(Vec::is_empty) {
                branches.push(Vec::new());
            }
            continue;
        }
        if let Some(last) = branches.last_mut() {
            last.push(rt);
        }
    }
    if branches.len() > 1 && branches.last().is_some_and(Vec::is_empty) {
        branches.pop();
    }
    let has_or = branches.len() > 1;
    let mut simple_literal_term = String::new();
    let mut has_negation = false;

    for branch_tokens in branches {
        let mut branch = QueryBranch::default();

        let mut branch_had_invalid_filter = false;
        let branch_len = branch_tokens.len();
        for raw_tok in branch_tokens {
            let mut token = raw_tok.text;
            let mut negated = false;
            if !raw_tok.starts_quoted
                && token.len() >= 2
                && (token.starts_with('!') || token.starts_with('-'))
            {
                let explicit_bang = token.starts_with('!');
                let rest = &token[1..];
                let is_negated_filter = rest.find(':').is_some_and(|idx| {
                    registry.find(&rest[..idx]).is_some()
                        || is_bare_drive_token(rest)
                        || is_drive_prefixed_token(rest)
                });
                if explicit_bang || branch_len > 1 || is_negated_filter {
                    negated = true;
                    token.remove(0);
                }
            }

            if !raw_tok.quoted && is_bare_drive_token(&token) {
                let drive_letter = token.as_bytes()[0] as char;
                let drive_root = format!("{drive_letter}:\\");
                let dr_owned = drive_root.clone();
                let dr_view = drive_root;
                let mut target = PredicateTarget {
                    query: &mut query,
                    branch: &mut branch,
                    has_or,
                    has_negation: &mut has_negation,
                };
                add_query_predicate(
                    &mut target,
                    Arc::new(move |c| same_volume(&dr_owned, &c.folder)),
                    Some(Arc::new(move |c| same_volume(&dr_view, c.folder))),
                    PredicateMeta {
                        requires_folder: true,
                        kind: PredicateKind::FolderName,
                        negated,
                    },
                );
                continue;
            }

            if is_drive_prefixed_token(&token) {
                let normalized = normalize_path_separators(&token);
                if !negated {
                    let leaf = normalized
                        .rsplit_once('\\')
                        .map_or(normalized.as_str(), |(_, l)| l);
                    let display_term = if leaf.is_empty() {
                        normalized.as_str()
                    } else {
                        leaf
                    };
                    if query.primary_term.is_empty() {
                        query.primary_term = display_term.to_string();
                    }
                    query.highlight_terms.push(display_term.to_string());
                }
                if normalized.contains(['*', '?']) {
                    let pattern = normalize_path_glob_pattern(&normalized);
                    let pat_owned = pattern.clone();
                    let pat_view = pattern;
                    let mut target = PredicateTarget {
                        query: &mut query,
                        branch: &mut branch,
                        has_or,
                        has_negation: &mut has_negation,
                    };
                    add_query_predicate(
                        &mut target,
                        Arc::new(move |c| {
                            glob_matches(&build_full_path(&c.folder, &c.name), &pat_owned)
                        }),
                        Some(Arc::new(move |c| {
                            glob_matches(&build_full_path_u16(c.folder, c.name), &pat_view)
                        })),
                        PredicateMeta {
                            requires_folder: true,
                            kind: PredicateKind::FolderName,
                            negated,
                        },
                    );
                } else {
                    let needle = AsciiFoldNeedle::new(&normalized);
                    let needle_view = needle.clone();
                    let mut target = PredicateTarget {
                        query: &mut query,
                        branch: &mut branch,
                        has_or,
                        has_negation: &mut has_negation,
                    };
                    add_query_predicate(
                        &mut target,
                        Arc::new(move |c| matches_full_path(&c.folder, &c.name, &needle)),
                        Some(Arc::new(move |c| {
                            matches_full_path_u16(c.folder, c.name, &needle_view)
                        })),
                        PredicateMeta {
                            requires_folder: true,
                            kind: PredicateKind::FolderName,
                            negated,
                        },
                    );
                }
                continue;
            }

            if let Some((key, value)) = token.split_once(':') {
                if let Some(definition) = registry.find(key) {
                    if let Some(parsed) = (definition.parse_value)(value) {
                        let normalized_key = key.to_ascii_lowercase();
                        let string_val = match &parsed {
                            FilterValue::Text(s) => Some(s.as_str()),
                            _ => None,
                        };
                        let folder_has_value =
                            normalized_key == "folder" && string_val.is_some_and(|s| !s.is_empty());
                        let requires_folder = folder_has_value || normalized_key == "path";
                        let kind = match normalized_key.as_str() {
                            "name" => PredicateKind::LiteralName,
                            "path" => PredicateKind::FolderName,
                            _ if folder_has_value => PredicateKind::FolderName,
                            "ext" => PredicateKind::Extension,
                            "size" => PredicateKind::Size,
                            "ondisk" | "allocated" => PredicateKind::AllocatedSize,
                            "modified" | "dm" | "date" | "created" => PredicateKind::Modified,
                            "kind" | "is" | "folder" => PredicateKind::Kind,
                            k if is_category_macro_key(k) => PredicateKind::Kind,
                            _ => PredicateKind::Unknown,
                        };
                        if kind == PredicateKind::LiteralName
                            && !negated
                            && let Some(s) = string_val
                        {
                            simple_literal_term = s.to_string();
                            record_literal_name_term(&mut query, s, false, has_or);
                        } else if normalized_key == "ext"
                            && !negated
                            && !has_or
                            && let Some(s) = string_val
                        {
                            let exts = split_extensions(s);
                            if exts.len() == 1 {
                                let dot_ext = format!(".{}", exts[0]);
                                if dot_ext.len() >= 3 && dot_ext.is_ascii() {
                                    query
                                        .folded_ascii_literal_terms
                                        .push(fold_ascii_to_u16_vec(&dot_ext));
                                }
                            }
                        } else if is_category_macro_key(&normalized_key)
                            && !negated
                            && let Some(s) = string_val
                            && !s.is_empty()
                        {
                            if s.contains(['*', '?']) {
                                record_glob_name_term(&mut query, s, false, has_or);
                            } else {
                                record_literal_name_term(&mut query, s, false, has_or);
                            }
                        }
                        let view_pred = definition.make_view_predicate.as_ref().map(|f| f(&parsed));
                        let mut target = PredicateTarget {
                            query: &mut query,
                            branch: &mut branch,
                            has_or,
                            has_negation: &mut has_negation,
                        };
                        add_query_predicate(
                            &mut target,
                            (definition.make_predicate)(&parsed),
                            view_pred,
                            PredicateMeta {
                                requires_folder,
                                kind,
                                negated,
                            },
                        );
                    } else {
                        query.invalid_filters.push(key.to_string());
                        branch_had_invalid_filter = true;
                    }
                    continue;
                }
                query.unrecognized_keys.push(key.to_string());
            }

            if token.contains(['\\', '/']) {
                let normalized = normalize_path_separators(&token);
                if !negated {
                    let leaf = normalized
                        .rsplit_once('\\')
                        .map_or(normalized.as_str(), |(_, l)| l);
                    let display_term = if leaf.is_empty() {
                        normalized.as_str()
                    } else {
                        leaf
                    };
                    if display_term.contains(['*', '?']) {
                        for run in extract_glob_literal_runs(display_term) {
                            if run != "." {
                                if query.primary_term.is_empty() {
                                    query.primary_term = run.to_string();
                                }
                                query.highlight_terms.push(run.to_string());
                            }
                        }
                    } else {
                        if query.primary_term.is_empty() {
                            query.primary_term = display_term.to_string();
                        }
                        query.highlight_terms.push(display_term.to_string());
                    }
                }
                if normalized.contains(['*', '?']) {
                    let pattern = normalize_path_glob_pattern(&normalized);
                    let pat_owned = pattern.clone();
                    let pat_view = pattern;
                    let mut target = PredicateTarget {
                        query: &mut query,
                        branch: &mut branch,
                        has_or,
                        has_negation: &mut has_negation,
                    };
                    add_query_predicate(
                        &mut target,
                        Arc::new(move |c| {
                            glob_matches(&build_full_path(&c.folder, &c.name), &pat_owned)
                        }),
                        Some(Arc::new(move |c| {
                            glob_matches(&build_full_path_u16(c.folder, c.name), &pat_view)
                        })),
                        PredicateMeta {
                            requires_folder: true,
                            kind: PredicateKind::FolderName,
                            negated,
                        },
                    );
                } else {
                    let needle = AsciiFoldNeedle::new(&normalized);
                    let needle_view = needle.clone();
                    let mut target = PredicateTarget {
                        query: &mut query,
                        branch: &mut branch,
                        has_or,
                        has_negation: &mut has_negation,
                    };
                    add_query_predicate(
                        &mut target,
                        Arc::new(move |c| matches_full_path(&c.folder, &c.name, &needle)),
                        Some(Arc::new(move |c| {
                            matches_full_path_u16(c.folder, c.name, &needle_view)
                        })),
                        PredicateMeta {
                            requires_folder: true,
                            kind: PredicateKind::FolderName,
                            negated,
                        },
                    );
                }
                continue;
            }

            if token.contains(['*', '?']) {
                record_glob_name_term(&mut query, &token, negated, has_or);
                let pat_owned = token.clone();
                let pat_u16: Vec<u16> = token.encode_utf16().collect();
                let mut target = PredicateTarget {
                    query: &mut query,
                    branch: &mut branch,
                    has_or,
                    has_negation: &mut has_negation,
                };
                add_query_predicate(
                    &mut target,
                    Arc::new(move |c| glob_matches(&c.name, &pat_owned)),
                    Some(Arc::new(move |c| glob_matches_u16(c.name, &pat_u16))),
                    PredicateMeta {
                        requires_folder: false,
                        kind: PredicateKind::GlobName,
                        negated,
                    },
                );
            } else {
                if !negated {
                    simple_literal_term = token.clone();
                    record_literal_name_term(&mut query, &token, false, has_or);
                }
                let needle = AsciiFoldNeedle::new(&token);
                let needle_view = needle.clone();
                let mut target = PredicateTarget {
                    query: &mut query,
                    branch: &mut branch,
                    has_or,
                    has_negation: &mut has_negation,
                };
                add_query_predicate(
                    &mut target,
                    Arc::new(move |c| needle.contains(&c.name)),
                    Some(Arc::new(move |c| {
                        needle_view.contains_u16(c.name, c.name_is_ascii)
                    })),
                    PredicateMeta {
                        requires_folder: false,
                        kind: PredicateKind::LiteralName,
                        negated,
                    },
                );
            }
        }

        // Prevent incomplete/invalid filters (e.g., "ext:", "size:>", "dm:", "kind:")
        // from producing an empty predicate list that matches 100% of the index.
        let branch_empty = if has_or {
            branch.predicates.is_empty()
        } else {
            query.predicates.is_empty()
        };
        if branch_empty && branch_had_invalid_filter {
            let mut target = PredicateTarget {
                query: &mut query,
                branch: &mut branch,
                has_or,
                has_negation: &mut has_negation,
            };
            add_query_predicate(
                &mut target,
                Arc::new(|_| false),
                Some(Arc::new(|_| false)),
                PredicateMeta {
                    requires_folder: false,
                    kind: PredicateKind::Unknown,
                    negated: false,
                },
            );
        }
        if has_or {
            query.or_branches.push(branch);
        }
    }

    if !has_or
        && !has_negation
        && query.view_compatible
        && !query.requires_folder
        && query.predicates.len() == 1
        && query.view_predicate_kinds.as_slice() == [PredicateKind::LiteralName]
        && !simple_literal_term.is_empty()
    {
        query.simple_literal_name = true;
        query.simple_literal_needle = Some(AsciiFoldNeedle::new(&simple_literal_term));
        query.simple_literal_term = simple_literal_term;
    }

    query
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_cand(
        name: &str,
        folder: &str,
        size_bytes: u64,
        allocated_bytes: u64,
        allocated_known: bool,
        is_directory: bool,
        id: u64,
    ) -> Candidate {
        Candidate {
            name: name.to_string(),
            folder: folder.to_string(),
            size_bytes,
            modified_time: 1000 + id,
            is_directory,
            created_time: 500 + id,
            volume_id: 1,
            id,
            parent_id: 0,
            persistent_indexed: true,
            allocated_size_bytes: allocated_bytes,
            allocated_size_known: allocated_known,
        }
    }

    fn check_parity(corpus: &[Candidate], query_text: &str, expected_ids: &[u64]) {
        let reg = FilterRegistry::with_defaults();
        let q = parse_query(query_text, reg);
        let mut owned_ids = Vec::new();
        let mut view_ids = Vec::new();
        for c in corpus {
            let mut buf = Vec::new();
            let v = CandidateView::from_candidate(c, &mut buf);
            if q.matches(c) {
                owned_ids.push(c.id);
            }
            if q.matches_view(&v, None) {
                view_ids.push(c.id);
            }
        }
        assert_eq!(owned_ids, expected_ids, "owned mismatch for `{query_text}`");
        assert_eq!(view_ids, expected_ids, "view mismatch for `{query_text}`");
    }

    #[test]
    fn filters_negation_or_branches_and_view_parity() {
        let corpus = vec![
            make_cand(
                "DesignDoc.pdf",
                r"C:\Work\Specs",
                2048,
                4096,
                true,
                false,
                1,
            ),
            make_cand("EmptyKnown.txt", r"C:\Work\Notes", 0, 0, true, false, 2),
            make_cand(
                "UnknownAlloc.txt",
                r"C:\Work\Notes",
                512,
                0,
                false,
                false,
                3,
            ),
            make_cand(
                "temp_cache.tmp",
                r"C:\Work\Build",
                8192,
                8192,
                true,
                false,
                4,
            ),
            make_cand("SubFolder", r"C:\Work", 0, 0, true, true, 5),
            make_cand(
                "Caf\u{00E9}_Report.md",
                r"C:\Work\Docs",
                1500,
                4096,
                true,
                false,
                6,
            ),
        ];

        check_parity(&corpus, "ext:pdf size:>1kb", &[1]);
        check_parity(&corpus, "ext:txt !empty", &[3]);
        check_parity(&corpus, "ondisk:>=0", &[1, 2, 4, 5, 6]);
        check_parity(&corpus, "allocated:>=0", &[1, 2, 4, 5, 6]);
        check_parity(&corpus, "ondisk:0", &[2, 5]);
        check_parity(&corpus, "ondisk:4096..8192", &[1, 4, 6]);
        check_parity(&corpus, "is:folder", &[5]);
        check_parity(&corpus, "is:empty", &[2]);
        check_parity(&corpus, "design OR caf\u{00E9}", &[1, 6]);
        check_parity(&corpus, "folder:notes ext:txt", &[2, 3]);
        check_parity(&corpus, "temp* -ext:pdf", &[4]);
        check_parity(&corpus, r#"regex:"^design.*\.pdf$""#, &[1]);

        let reg = FilterRegistry::with_defaults();
        let bad = parse_query("boguskey:123 size:notanumber", reg);
        assert_eq!(bad.unrecognized_keys.len(), 1);
        assert_eq!(bad.invalid_filters.len(), 1);

        let too_long_regex = format!("regex:{}", "a".repeat(257));
        let bad_regex = parse_query(&too_long_regex, reg);
        assert_eq!(bad_regex.invalid_filters, vec!["regex"]);
        for c in &corpus {
            assert!(!bad_regex.matches(c));
        }
    }

    #[test]
    fn multi_ext_dm_alias_size_buckets_and_incomplete_safety() {
        let ext_corpus = vec![
            make_cand("clip.mp4", r"C:\Media", 100, 4096, true, false, 1),
            make_cand("movie.MKV", r"C:\Media", 200, 4096, true, false, 2),
            make_cand("intro.mov", r"C:\Media", 300, 4096, true, false, 3),
            make_cand("readme.txt", r"C:\Media", 50, 4096, true, false, 4),
            make_cand("sample.avi", r"C:\Media", 400, 4096, true, false, 5),
        ];
        check_parity(&ext_corpus, "ext:mp4;*.mkv,.mov", &[1, 2, 3]);
        check_parity(&ext_corpus, "!ext:mp4;*.mkv,.mov", &[4, 5]);

        let now_ft = win32::current_filetime();
        let mut date_corpus = vec![
            make_cand("today.log", r"C:\Logs", 100, 4096, true, false, 1),
            make_cand("three_days.log", r"C:\Logs", 100, 4096, true, false, 2),
            make_cand("twenty_days.log", r"C:\Logs", 100, 4096, true, false, 3),
        ];
        date_corpus[0].modified_time = now_ft;
        date_corpus[1].modified_time = now_ft - 3 * K_FILETIME_TICKS_PER_DAY;
        date_corpus[2].modified_time = now_ft - 20 * K_FILETIME_TICKS_PER_DAY;
        check_parity(&date_corpus, "dm:today", &[1]);
        check_parity(&date_corpus, "dm:today..today", &[1]);
        check_parity(&date_corpus, "dm:last7days", &[1, 2]);
        check_parity(&date_corpus, "!dm:today", &[2, 3]);

        let size_corpus = vec![
            make_cand("s_empty.bin", r"C:\S", 0, 0, true, false, 1),
            make_cand("s_tiny.bin", r"C:\S", 5 * K_KIB, 8 * K_KIB, true, false, 2),
            make_cand(
                "s_small.bin",
                r"C:\S",
                50 * K_KIB,
                52 * K_KIB,
                true,
                false,
                3,
            ),
            make_cand(
                "s_medium.bin",
                r"C:\S",
                512 * K_KIB,
                512 * K_KIB,
                true,
                false,
                4,
            ),
            make_cand("s_large.bin", r"C:\S", 4 * K_MIB, 4 * K_MIB, true, false, 5),
            make_cand(
                "s_huge.bin",
                r"C:\S",
                64 * K_MIB,
                64 * K_MIB,
                true,
                false,
                6,
            ),
            make_cand(
                "s_gigantic.bin",
                r"C:\S",
                200 * K_MIB,
                200 * K_MIB,
                true,
                false,
                7,
            ),
        ];
        check_parity(&size_corpus, "size:empty", &[1]);
        check_parity(&size_corpus, "size:tiny", &[2]);
        check_parity(&size_corpus, "size:large", &[5]);
        check_parity(&size_corpus, "size:huge", &[6]);
        check_parity(&size_corpus, "size:1kb..1mb", &[2, 3, 4]);
        check_parity(&size_corpus, "size:4mb..64mb", &[5, 6]);

        let macro_corpus = vec![
            make_cand("SrcDir", r"C:\Repo", 0, 0, true, true, 1),
            make_cand("demo.mp4", r"C:\Media", 1024, 4096, true, false, 2),
            make_cand("photo.PNG", r"C:\Media", 2048, 4096, true, false, 3),
            make_cand("spec.pdf", r"C:\Docs", 3072, 4096, true, false, 4),
            make_cand(
                "SearchPanel.cpp",
                r"C:\Repo\src\ui",
                4096,
                4096,
                true,
                false,
                5,
            ),
            make_cand("bundle.zip", r"C:\Releases", 8192, 8192, true, false, 6),
            make_cand(
                "FastFiles.exe",
                r"C:\Releases",
                16384,
                16384,
                true,
                false,
                7,
            ),
            make_cand("track.mp3", r"C:\Audio", 2048, 4096, true, false, 8),
        ];
        let reg = FilterRegistry::with_defaults();
        assert!(!parse_query("folder:", reg).requires_folder);
        check_parity(&macro_corpus, "folder:", &[1]);
        check_parity(&macro_corpus, "dir:", &[1]);
        check_parity(&macro_corpus, "dir:src", &[1]);
        check_parity(&macro_corpus, "file:", &[2, 3, 4, 5, 6, 7, 8]);
        check_parity(&macro_corpus, "file:panel", &[5]);
        check_parity(&macro_corpus, "video:", &[2]);
        check_parity(&macro_corpus, "pic:", &[3]);
        check_parity(&macro_corpus, "doc:", &[4]);
        check_parity(&macro_corpus, "code:", &[5]);
        check_parity(&macro_corpus, "code:search", &[5]);
        check_parity(&macro_corpus, "zip:", &[6]);
        check_parity(&macro_corpus, "exe:", &[7]);
        check_parity(&macro_corpus, "audio:", &[8]);
        check_parity(&macro_corpus, "!folder:", &[2, 3, 4, 5, 6, 7, 8]);
        check_parity(&macro_corpus, "file: !code: !exe:", &[2, 3, 4, 6, 8]);

        // Incomplete filter safety: MUST return 0 matches.
        for incomplete in ["ext:", "size:>", "dm:", "kind:", "ext: OR size:>"] {
            let q = parse_query(incomplete, reg);
            assert!(!q.invalid_filters.is_empty());
            for c in &macro_corpus {
                let mut buf = Vec::new();
                let v = CandidateView::from_candidate(c, &mut buf);
                assert!(!q.matches(c), "{incomplete} matched owned");
                assert!(!q.matches_view(&v, None), "{incomplete} matched view");
            }
        }
    }

    #[test]
    fn bare_drive_and_relative_path_tokens() {
        let corpus = vec![
            make_cand(
                "SearchPanel.cpp",
                r"C:\Repo\src\ui",
                4096,
                4096,
                true,
                false,
                1,
            ),
            make_cand(
                "SearchPanel.cpp",
                r"C:\Repo\src\engine",
                4096,
                4096,
                true,
                false,
                2,
            ),
            make_cand("README.md", r"D:\Repo\src\ui", 512, 4096, true, false, 3),
            make_cand("Notes.txt", r"c:\Users\Alice", 256, 4096, true, false, 4),
        ];
        check_parity(&corpus, "c:", &[1, 2, 4]);
        check_parity(&corpus, "d:", &[3]);
        check_parity(&corpus, "!c:", &[3]);
        check_parity(&corpus, r"src\ui\SearchPanel", &[1]);
        check_parity(&corpus, "src/ui/SearchPanel", &[1]);
        check_parity(&corpus, "src/ui/README", &[3]);
    }
}
