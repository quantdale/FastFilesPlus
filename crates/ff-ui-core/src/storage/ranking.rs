//! Committed storage category rulesets and exhaustive, cancellable per-filter ranking
//! with directory-sized scratch (`O(D)`) and independent logical/allocated metrics (S4–S7).

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::hash::{BuildHasherDefault, Hasher};

use super::tree::{
    AllocationCoverage, CategorySummary, ExtensionSummary, K_STORAGE_CATEGORY_COUNT,
    K_STORAGE_CATEGORY_OTHER, StorageNode, StorageTree, node_metric_bytes,
};

/// Maximum number of storage categories supported (index `0` is always `"other"` / `"Other"`).
/// Fits within `StorageNode::category_index: u8` while leaving headroom for user-defined groups.
pub const K_MAX_STORAGE_CATEGORIES: usize = 64;

/// Minimum size threshold (10 MiB) for the `RecentLarge` leaderboard under the active metric.
pub const K_RECENT_LARGE_MIN_BYTES: u64 = 10 * 1024 * 1024;

/// 30-day window in Windows FILETIME 100ns ticks for `RecentLarge`.
pub const K_THIRTY_DAYS_FILETIME: u64 = 30 * 24 * 60 * 60 * 10_000_000;

/// Default UI row cap applied *after* filtering and exhaustive ranking.
pub const K_DEFAULT_RANKING_LIMIT: usize = 200;

#[derive(Default)]
struct FastRulesetHasher(u64);

impl Hasher for FastRulesetHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        let (chunks, rem) = bytes.as_chunks::<8>();
        for &chunk in chunks {
            let word = u64::from_ne_bytes(chunk);
            h = (h.rotate_left(5) ^ word).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
        for &b in rem {
            h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
        self.0 = h;
    }
}

type RulesetExtMap = HashMap<String, u8, BuildHasherDefault<FastRulesetHasher>>;

/// Normalized metadata for a single active storage category slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageCategoryRule {
    pub index: u8,
    pub id: String,
    pub label: String,
}

/// Versioned, immutable storage category classification ruleset built from committed
/// settings (`Settings::storage_categories`).
///
/// Classification rules (S6):
/// - Index `0` is always `"other"` / `"Other"` and receives all unknown or extensionless files.
/// - Up to [`K_MAX_STORAGE_CATEGORIES`] total categories (`0..64`) are supported (`0` plus up to
///   63 configured categories).
/// - Extensions are normalized case-insensitively with a leading `.` (e.g. `"RS"` -> `".rs"`).
/// - **Duplicate extension precedence**: **last-defined category wins**, matching
///   `CategoryEngine::rebuild_extension_index` and the Settings UI's append-new-category flow.
#[derive(Debug, Clone)]
pub struct StorageCategoryRuleset {
    revision: u64,
    is_default: bool,
    categories: Vec<StorageCategoryRule>,
    ext_to_category: RulesetExtMap,
    normalized_signature: Vec<(String, Vec<String>)>,
}

impl Default for StorageCategoryRuleset {
    fn default() -> Self {
        Self::from_defaults(0)
    }
}

fn built_in_display_label(raw_name: &str) -> Option<&'static str> {
    match raw_name {
        "video" => Some("Video"),
        "videos" => Some("Videos"),
        "audio" => Some("Audio"),
        "image" => Some("Image"),
        "images" => Some("Images"),
        "document" => Some("Document"),
        "documents" => Some("Documents"),
        "archive" => Some("Archive"),
        "archives" => Some("Archives"),
        "executable" => Some("Executable"),
        "apps" => Some("Apps & Installers"),
        "development" => Some("Development"),
        "code" => Some("Code"),
        "vm-image" => Some("VM Image"),
        "vms" => Some("VMs & Disk Images"),
        "game" => Some("Game"),
        "games" => Some("Games"),
        _ => None,
    }
}

fn normalize_rule_extension(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let body = trimmed.trim_start_matches('.');
    if body.is_empty() || body.contains(['\\', '/', ' ', ';']) {
        return None;
    }
    let mut normalized = String::with_capacity(body.len() + 1);
    normalized.push('.');
    if body.is_ascii() {
        for b in body.bytes() {
            normalized.push(b.to_ascii_lowercase() as char);
        }
    } else {
        normalized.push_str(&body.to_lowercase());
    }
    Some(normalized)
}

/// The entries of a `;`-separated extension list that no file name can match. A file counts by the
/// part after its last dot, so `.tar.gz` is one of them.
#[must_use]
pub fn unmatchable_rule_extensions(list: &str) -> Vec<&str> {
    list.split(';')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .filter(|entry| {
            normalize_rule_extension(entry)
                .is_none_or(|ext| StorageTree::extract_lower_extension(&format!("x{ext}")) != ext)
        })
        .collect()
}

impl StorageCategoryRuleset {
    /// Constructs the built-in 10-category default ruleset matching [`StorageTree::classify_extension`].
    #[must_use]
    pub fn from_defaults(revision: u64) -> Self {
        let mut categories = Vec::with_capacity(K_STORAGE_CATEGORY_COUNT);
        for c in 0..K_STORAGE_CATEGORY_COUNT {
            let idx = c as u8;
            categories.push(StorageCategoryRule {
                index: idx,
                id: StorageTree::category_id(idx).to_owned(),
                label: StorageTree::category_label(idx).to_owned(),
            });
        }
        Self {
            revision,
            is_default: true,
            categories,
            ext_to_category: RulesetExtMap::default(),
            normalized_signature: Vec::new(),
        }
    }

    /// Constructs a ruleset from committed `Settings::storage_categories` (`(name, ";"-separated exts)`).
    ///
    /// Empty or entirely invalid category lists fall back cleanly to built-in defaults.
    #[must_use]
    pub fn from_settings(entries: &[(String, String)], revision: u64) -> Self {
        if entries.is_empty() {
            return Self::from_defaults(revision);
        }

        let mut categories =
            Vec::with_capacity(entries.len().min(K_MAX_STORAGE_CATEGORIES - 1) + 1);
        categories.push(StorageCategoryRule {
            index: K_STORAGE_CATEGORY_OTHER,
            id: StorageTree::category_id(K_STORAGE_CATEGORY_OTHER).to_owned(),
            label: StorageTree::category_label(K_STORAGE_CATEGORY_OTHER).to_owned(),
        });

        let mut ext_to_category = RulesetExtMap::default();
        let mut normalized_signature = Vec::new();

        for (raw_name, raw_exts) in entries {
            if categories.len() >= K_MAX_STORAGE_CATEGORIES {
                break;
            }
            let trimmed_name = raw_name.trim();
            if trimmed_name.is_empty() {
                continue;
            }
            let mut exts = Vec::new();
            for token in raw_exts.split(';') {
                if let Some(norm) = normalize_rule_extension(token) {
                    exts.push(norm);
                }
            }
            if exts.is_empty() {
                continue;
            }

            let cat_idx = categories.len() as u8;
            let id = trimmed_name.to_lowercase();
            let label = built_in_display_label(trimmed_name)
                .map_or_else(|| trimmed_name.to_owned(), str::to_owned);

            for ext in &exts {
                // Last-defined category wins on duplicate extensions.
                ext_to_category.insert(ext.clone(), cat_idx);
            }
            normalized_signature.push((label.clone(), exts));
            categories.push(StorageCategoryRule {
                index: cat_idx,
                id,
                label,
            });
        }

        if categories.len() <= 1 {
            return Self::from_defaults(revision);
        }

        Self {
            revision,
            is_default: false,
            categories,
            ext_to_category,
            normalized_signature,
        }
    }

    /// Returns a copy of this ruleset with an updated revision number.
    #[must_use]
    pub fn with_revision(&self, revision: u64) -> Self {
        let mut cloned = self.clone();
        cloned.revision = revision;
        cloned
    }

    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    #[must_use]
    pub const fn is_default(&self) -> bool {
        self.is_default
    }

    #[must_use]
    pub fn category_count(&self) -> usize {
        self.categories.len()
    }

    #[must_use]
    pub fn categories(&self) -> &[StorageCategoryRule] {
        &self.categories
    }

    /// Returns `true` when `other` defines the exact same classification rules and labels,
    /// ignoring `revision`.
    #[must_use]
    pub fn same_rules_as(&self, other: &Self) -> bool {
        self.is_default == other.is_default
            && self.normalized_signature == other.normalized_signature
    }

    #[must_use]
    pub fn category_label(&self, cat: u8) -> &str {
        self.categories
            .get(usize::from(cat))
            .map_or("Other", |r| r.label.as_str())
    }

    #[must_use]
    pub fn category_id(&self, cat: u8) -> &str {
        self.categories
            .get(usize::from(cat))
            .map_or("other", |r| r.id.as_str())
    }

    /// Finds the category index whose `id` or `label` matches `name` (case-insensitive).
    #[must_use]
    pub fn find_category_index(&self, name: &str) -> Option<u8> {
        let needle = name.trim();
        self.categories
            .iter()
            .find(|r| r.id.eq_ignore_ascii_case(needle) || r.label.eq_ignore_ascii_case(needle))
            .map(|r| r.index)
    }

    /// Classifies an extension (with or without leading `.`, any ASCII/Unicode case) into
    /// a category index in `0..self.category_count()`. Unknown extensions return `0` (`Other`).
    #[must_use]
    pub fn classify_extension(&self, ext: &str) -> u8 {
        if ext.is_empty() {
            return K_STORAGE_CATEGORY_OTHER;
        }
        if self.is_default {
            if ext.is_ascii() {
                let mut buf = [0u8; 32];
                let bytes = ext.as_bytes();
                let body = if bytes.first() == Some(&b'.') {
                    &bytes[1..]
                } else {
                    bytes
                };
                if body.is_empty() || body.len() >= buf.len() {
                    return K_STORAGE_CATEGORY_OTHER;
                }
                buf[0] = b'.';
                for (dst, &src) in buf[1..1 + body.len()].iter_mut().zip(body.iter()) {
                    *dst = src.to_ascii_lowercase();
                }
                let key = std::str::from_utf8(&buf[..1 + body.len()]).unwrap_or("");
                return StorageTree::classify_extension(key);
            }
            return StorageTree::classify_extension(&ext.to_lowercase());
        }

        if ext.is_ascii() {
            let bytes = ext.as_bytes();
            let mut start = 0usize;
            while start < bytes.len() && bytes[start] == b'.' {
                start += 1;
            }
            let body = &bytes[start..];
            if body.is_empty() {
                return K_STORAGE_CATEGORY_OTHER;
            }
            if body.len() < 32 {
                let mut buf = [0u8; 32];
                buf[0] = b'.';
                for (dst, &src) in buf[1..1 + body.len()].iter_mut().zip(body.iter()) {
                    *dst = src.to_ascii_lowercase();
                }
                let key = std::str::from_utf8(&buf[..1 + body.len()]).unwrap_or("");
                return self
                    .ext_to_category
                    .get(key)
                    .copied()
                    .unwrap_or(K_STORAGE_CATEGORY_OTHER);
            }
        }
        let Some(norm) = normalize_rule_extension(ext) else {
            return K_STORAGE_CATEGORY_OTHER;
        };
        self.ext_to_category
            .get(&norm)
            .copied()
            .unwrap_or(K_STORAGE_CATEGORY_OTHER)
    }

    /// Maps every interned extension ID in `extensions` to its effective category index.
    #[must_use]
    pub fn map_tree_extensions(&self, extensions: &[String]) -> Vec<u8> {
        let mut out = Vec::with_capacity(extensions.len().max(1));
        for (idx, ext) in extensions.iter().enumerate() {
            if idx == 0 || ext.is_empty() {
                out.push(K_STORAGE_CATEGORY_OTHER);
            } else {
                out.push(self.classify_extension(ext));
            }
        }
        if out.is_empty() {
            out.push(K_STORAGE_CATEGORY_OTHER);
        }
        out
    }

    /// Exports `(id, label)` pairs indexed by category index for [`StorageTree::category_labels`].
    #[must_use]
    pub fn category_labels_table(&self) -> Vec<(String, String)> {
        self.categories
            .iter()
            .map(|r| (r.id.clone(), r.label.clone()))
            .collect()
    }
}

/// Cache key identifying a ranked storage view variant across all 4 leaderboard tabs.
///
/// Tab switches reuse the same [`StorageRankingSnapshot`] without re-scanning the tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StorageRankingKey {
    pub tree_generation: u64,
    pub ruleset_revision: u64,
    /// `-1` for all categories, or `0..64` for a specific category index.
    pub category_filter: i8,
    pub use_allocated: bool,
}

/// Ranked folder row preserving independent logical, measured allocated, and estimated
/// physical quantities plus truthfulness metadata (A4–A6, S5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RankedFolderEntry {
    pub node_idx: u32,
    pub logical_bytes: u64,
    /// Measured physical allocated bytes only (for matching files within subtree).
    pub allocated_bytes: u64,
    /// Combined physical estimate (measured + logical fallback for unknown allocation).
    pub estimated_allocated_bytes: u64,
    pub allocation_coverage: AllocationCoverage,
    pub identity_uncertain: bool,
    pub is_partial: bool,
    pub file_count: u32,
}

impl RankedFolderEntry {
    #[must_use]
    pub const fn effective_allocated_bytes(&self) -> u64 {
        match self.allocation_coverage {
            AllocationCoverage::Exact => self.allocated_bytes,
            AllocationCoverage::Partial | AllocationCoverage::Unknown => {
                self.estimated_allocated_bytes
            }
        }
    }

    #[must_use]
    pub const fn metric_bytes(&self, use_allocated: bool) -> u64 {
        if use_allocated {
            self.effective_allocated_bytes()
        } else {
            self.logical_bytes
        }
    }
}

/// Complete, bounded per-filter ranking snapshot reusable across all 4 Storage Analysis tabs.
#[derive(Debug, Clone, Default)]
pub struct StorageRankingSnapshot {
    pub key: Option<StorageRankingKey>,
    pub largest_files: Vec<u32>,
    pub largest_folders: Vec<RankedFolderEntry>,
    pub recent_large_files: Vec<u32>,
    pub extensions: Vec<ExtensionSummary>,
    pub category_breakdown: Vec<CategorySummary>,
    /// Largest non-root folder under the active metric (across all categories) for the KPI strip.
    pub largest_folder_node_idx: u32,
    /// Working scratch bytes allocated during computation (bounded to `O(D)` directories).
    pub scratch_bytes: usize,
}

impl StorageRankingSnapshot {
    /// Approximate heap bytes retained by this cached ranking variant.
    #[must_use]
    pub fn estimated_heap_bytes(&self) -> usize {
        let mut bytes = self.largest_files.capacity() * std::mem::size_of::<u32>()
            + self.largest_folders.capacity() * std::mem::size_of::<RankedFolderEntry>()
            + self.recent_large_files.capacity() * std::mem::size_of::<u32>()
            + self.extensions.capacity() * std::mem::size_of::<ExtensionSummary>()
            + self.category_breakdown.capacity() * std::mem::size_of::<CategorySummary>();
        for c in &self.category_breakdown {
            bytes += c.id.capacity() + c.label.capacity();
        }
        bytes
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
struct RankedNodeCandidate {
    primary_bytes: u64,
    logical_bytes: u64,
    node_idx: u32,
}

impl Ord for RankedNodeCandidate {
    fn cmp(&self, other: &Self) -> Ordering {
        // Min-heap by (primary_bytes desc, logical_bytes desc, node_idx asc):
        // the *worst* item sits at the top of BinaryHeap (max-heap).
        other
            .primary_bytes
            .cmp(&self.primary_bytes)
            .then_with(|| other.logical_bytes.cmp(&self.logical_bytes))
            .then_with(|| self.node_idx.cmp(&other.node_idx))
    }
}

impl PartialOrd for RankedNodeCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[inline]
fn push_top_k_node(
    heap: &mut BinaryHeap<RankedNodeCandidate>,
    limit: usize,
    candidate: RankedNodeCandidate,
    min_primary: &mut u64,
) {
    if limit == 0 {
        return;
    }
    if heap.len() < limit {
        heap.push(candidate);
        if heap.len() == limit
            && let Some(top) = heap.peek()
        {
            *min_primary = top.primary_bytes;
        }
        return;
    }
    if candidate.primary_bytes < *min_primary {
        return;
    }
    let mut replaced = false;
    if let Some(mut top) = heap.peek_mut() {
        let better = (candidate.primary_bytes > top.primary_bytes)
            || (candidate.primary_bytes == top.primary_bytes
                && candidate.logical_bytes > top.logical_bytes)
            || (candidate.primary_bytes == top.primary_bytes
                && candidate.logical_bytes == top.logical_bytes
                && candidate.node_idx < top.node_idx);
        if better {
            *top = candidate;
            replaced = true;
        }
    }
    if replaced && let Some(top) = heap.peek() {
        *min_primary = top.primary_bytes;
    }
}

fn drain_top_k_nodes(heap: BinaryHeap<RankedNodeCandidate>) -> Vec<u32> {
    let mut items: Vec<RankedNodeCandidate> = heap.into_iter().collect();
    items.sort_unstable_by(|a, b| {
        b.primary_bytes
            .cmp(&a.primary_bytes)
            .then_with(|| b.logical_bytes.cmp(&a.logical_bytes))
            .then_with(|| a.node_idx.cmp(&b.node_idx))
    });
    items.into_iter().map(|i| i.node_idx).collect()
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
struct RankedFolderCandidate {
    primary_bytes: u64,
    entry: RankedFolderEntry,
}

impl Ord for RankedFolderCandidate {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .primary_bytes
            .cmp(&self.primary_bytes)
            .then_with(|| other.entry.logical_bytes.cmp(&self.entry.logical_bytes))
            .then_with(|| self.entry.node_idx.cmp(&other.entry.node_idx))
    }
}

impl PartialOrd for RankedFolderCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[inline]
fn push_top_k_folder(
    heap: &mut BinaryHeap<RankedFolderCandidate>,
    limit: usize,
    candidate: RankedFolderCandidate,
    min_primary: &mut u64,
) {
    if limit == 0 {
        return;
    }
    if heap.len() < limit {
        heap.push(candidate);
        if heap.len() == limit
            && let Some(top) = heap.peek()
        {
            *min_primary = top.primary_bytes;
        }
        return;
    }
    if candidate.primary_bytes < *min_primary {
        return;
    }
    let mut replaced = false;
    if let Some(mut top) = heap.peek_mut() {
        let better = (candidate.primary_bytes > top.primary_bytes)
            || (candidate.primary_bytes == top.primary_bytes
                && candidate.entry.logical_bytes > top.entry.logical_bytes)
            || (candidate.primary_bytes == top.primary_bytes
                && candidate.entry.logical_bytes == top.entry.logical_bytes
                && candidate.entry.node_idx < top.entry.node_idx);
        if better {
            *top = candidate;
            replaced = true;
        }
    }
    if replaced && let Some(top) = heap.peek() {
        *min_primary = top.primary_bytes;
    }
}

fn drain_top_k_folders(heap: BinaryHeap<RankedFolderCandidate>) -> Vec<RankedFolderEntry> {
    let mut items: Vec<RankedFolderCandidate> = heap.into_iter().collect();
    items.sort_unstable_by(|a, b| {
        b.primary_bytes
            .cmp(&a.primary_bytes)
            .then_with(|| b.entry.logical_bytes.cmp(&a.entry.logical_bytes))
            .then_with(|| a.entry.node_idx.cmp(&b.entry.node_idx))
    });
    items.into_iter().map(|i| i.entry).collect()
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
struct RankedExtCandidate {
    primary_bytes: u64,
    summary: ExtensionSummary,
}

impl Ord for RankedExtCandidate {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .primary_bytes
            .cmp(&self.primary_bytes)
            .then_with(|| other.summary.logical_bytes.cmp(&self.summary.logical_bytes))
            .then_with(|| other.summary.file_count.cmp(&self.summary.file_count))
            .then_with(|| self.summary.ext_id.cmp(&other.summary.ext_id))
    }
}

impl PartialOrd for RankedExtCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[inline]
fn push_top_k_ext(
    heap: &mut BinaryHeap<RankedExtCandidate>,
    limit: usize,
    candidate: RankedExtCandidate,
    min_primary: &mut u64,
) {
    if limit == 0 {
        return;
    }
    if heap.len() < limit {
        heap.push(candidate);
        if heap.len() == limit
            && let Some(top) = heap.peek()
        {
            *min_primary = top.primary_bytes;
        }
        return;
    }
    if candidate.primary_bytes < *min_primary {
        return;
    }
    let mut replaced = false;
    if let Some(mut top) = heap.peek_mut() {
        let better = (candidate.primary_bytes > top.primary_bytes)
            || (candidate.primary_bytes == top.primary_bytes
                && candidate.summary.logical_bytes > top.summary.logical_bytes)
            || (candidate.primary_bytes == top.primary_bytes
                && candidate.summary.logical_bytes == top.summary.logical_bytes
                && candidate.summary.file_count > top.summary.file_count)
            || (candidate.primary_bytes == top.primary_bytes
                && candidate.summary.logical_bytes == top.summary.logical_bytes
                && candidate.summary.file_count == top.summary.file_count
                && candidate.summary.ext_id < top.summary.ext_id);
        if better {
            *top = candidate;
            replaced = true;
        }
    }
    if replaced && let Some(top) = heap.peek() {
        *min_primary = top.primary_bytes;
    }
}

fn drain_top_k_exts(heap: BinaryHeap<RankedExtCandidate>) -> Vec<ExtensionSummary> {
    let mut items: Vec<RankedExtCandidate> = heap.into_iter().collect();
    items.sort_unstable_by(|a, b| {
        b.primary_bytes
            .cmp(&a.primary_bytes)
            .then_with(|| b.summary.logical_bytes.cmp(&a.summary.logical_bytes))
            .then_with(|| b.summary.file_count.cmp(&a.summary.file_count))
            .then_with(|| a.summary.ext_id.cmp(&b.summary.ext_id))
    });
    items.into_iter().map(|i| i.summary).collect()
}

#[derive(Debug, Clone, Copy)]
struct BfsDir {
    node_idx: u32,
    first_child_dir: u32,
    child_dir_count: u32,
}

const K_ACCUM_HAS_KNOWN: u8 = 1 << 0;
const K_ACCUM_HAS_UNKNOWN: u8 = 1 << 1;
const K_ACCUM_IDENTITY_UNCERTAIN: u8 = 1 << 2;

#[derive(Debug, Clone, Copy, Default)]
struct FolderAccum {
    logical_bytes: u64,
    measured_allocated_bytes: u64,
    estimated_allocated_bytes: u64,
    file_count: u32,
    flags: u8,
}

impl FolderAccum {
    #[inline]
    const fn coverage(&self) -> AllocationCoverage {
        let has_known = (self.flags & K_ACCUM_HAS_KNOWN) != 0;
        let has_unknown = (self.flags & K_ACCUM_HAS_UNKNOWN) != 0;
        if !has_unknown {
            AllocationCoverage::Exact
        } else if has_known {
            AllocationCoverage::Partial
        } else {
            AllocationCoverage::Unknown
        }
    }

    #[inline]
    const fn effective_allocated(&self) -> u64 {
        match self.coverage() {
            AllocationCoverage::Exact => self.measured_allocated_bytes,
            AllocationCoverage::Partial | AllocationCoverage::Unknown => {
                self.estimated_allocated_bytes
            }
        }
    }

    #[inline]
    fn add_file(&mut self, node: &StorageNode) {
        self.logical_bytes = self.logical_bytes.saturating_add(node.logical_bytes);
        self.measured_allocated_bytes = self
            .measured_allocated_bytes
            .saturating_add(node.allocated_bytes);
        self.estimated_allocated_bytes = self
            .estimated_allocated_bytes
            .saturating_add(node.effective_allocated_bytes());
        self.file_count = self.file_count.saturating_add(1);
        if node.is_allocated_known() {
            self.flags |= K_ACCUM_HAS_KNOWN;
        } else {
            self.flags |= K_ACCUM_HAS_UNKNOWN;
        }
        if node.is_identity_uncertain() {
            self.flags |= K_ACCUM_IDENTITY_UNCERTAIN;
        }
    }

    #[inline]
    fn merge_child(&mut self, child: &Self) {
        if child.file_count == 0 {
            return;
        }
        self.logical_bytes = self.logical_bytes.saturating_add(child.logical_bytes);
        self.measured_allocated_bytes = self
            .measured_allocated_bytes
            .saturating_add(child.measured_allocated_bytes);
        self.estimated_allocated_bytes = self
            .estimated_allocated_bytes
            .saturating_add(child.estimated_allocated_bytes);
        self.file_count = self.file_count.saturating_add(child.file_count);
        self.flags |= child.flags;
    }
}

#[inline]
const fn resolve_coverage(has_known: bool, has_unknown: bool) -> AllocationCoverage {
    if !has_unknown {
        AllocationCoverage::Exact
    } else if has_known {
        AllocationCoverage::Partial
    } else {
        AllocationCoverage::Unknown
    }
}

#[inline]
fn folder_entry_from_node(idx: u32, node: &StorageNode) -> RankedFolderEntry {
    RankedFolderEntry {
        node_idx: idx,
        logical_bytes: node.logical_bytes,
        allocated_bytes: node.allocated_bytes,
        estimated_allocated_bytes: node.effective_allocated_bytes(),
        allocation_coverage: node.allocation_coverage(),
        identity_uncertain: node.is_identity_uncertain(),
        is_partial: node.is_partial(),
        file_count: node.file_count,
    }
}

/// Computes exhaustive per-filter, metric-independent rankings synchronously (non-cancellable).
#[must_use]
pub fn compute_storage_ranking_snapshot(
    tree: &StorageTree,
    ruleset: &StorageCategoryRuleset,
    category_filter: i8,
    use_allocated: bool,
    limit: usize,
) -> StorageRankingSnapshot {
    compute_storage_ranking_snapshot_cancellable(
        tree,
        ruleset,
        category_filter,
        use_allocated,
        limit,
        || false,
    )
    .unwrap_or_default()
}

/// Computes exhaustive rankings over all eligible files, folders, recent large files,
/// extensions, and categories before applying `limit` (typically `200`).
///
/// Guarantees:
/// - Applies `ruleset`, `category_filter`, `tree.recent_cutoff_ft`, and `use_allocated`
///   to **every** eligible item before limiting rows (S4, S5, S6).
/// - Uses directory-only scratch (`O(D)` — never `O(N)`) and walks each child range once (S7).
/// - Uses bounded top-`limit` min-heaps for all four leaderboards (never clones the full
///   extension table before truncation).
/// - Returns `None` promptly when `is_cancelled()` becomes `true`.
pub fn compute_storage_ranking_snapshot_cancellable(
    tree: &StorageTree,
    ruleset: &StorageCategoryRuleset,
    category_filter: i8,
    use_allocated: bool,
    limit: usize,
    is_cancelled: impl Fn() -> bool,
) -> Option<StorageRankingSnapshot> {
    if is_cancelled() {
        return None;
    }
    let node_count = tree.nodes.len();
    if node_count == 0 {
        return Some(StorageRankingSnapshot {
            largest_folder_node_idx: u32::MAX,
            ..Default::default()
        });
    }

    let limit = limit.max(1);
    let cat_count = ruleset.category_count().clamp(1, K_MAX_STORAGE_CATEGORIES);
    let use_ruleset_ext_map = !ruleset.is_default() || tree.category_ruleset_revision != 0;
    let ext_cats: Vec<u8> = if use_ruleset_ext_map {
        ruleset.map_tree_extensions(&tree.extensions)
    } else {
        Vec::new()
    };

    let effective_cat = |node: &StorageNode| -> u8 {
        if use_ruleset_ext_map {
            ext_cats
                .get(usize::from(node.ext_id))
                .copied()
                .unwrap_or(K_STORAGE_CATEGORY_OTHER)
        } else if usize::from(node.category_index) < cat_count {
            node.category_index
        } else {
            K_STORAGE_CATEGORY_OTHER
        }
    };

    let recent_cutoff_ft = tree.recent_cutoff_ft;
    let mut largest_file_heap = BinaryHeap::with_capacity(limit + 1);
    let mut largest_folder_heap = BinaryHeap::with_capacity(limit + 1);
    let mut recent_large_heap = BinaryHeap::with_capacity(limit + 1);
    let mut min_file_primary = 0u64;
    let mut min_folder_primary = 0u64;
    let mut min_recent_primary = 0u64;

    let mut global_largest_folder_idx = u32::MAX;
    let mut global_largest_folder_primary = 0u64;
    let mut global_largest_folder_logical = 0u64;

    let mut consider_global_largest_folder = |idx: u32, node: &StorageNode| {
        if idx == 0 {
            return;
        }
        let primary = node_metric_bytes(node, use_allocated);
        if primary == 0 && node.logical_bytes == 0 {
            return;
        }
        let better = global_largest_folder_idx == u32::MAX
            || primary > global_largest_folder_primary
            || (primary == global_largest_folder_primary
                && node.logical_bytes > global_largest_folder_logical)
            || (primary == global_largest_folder_primary
                && node.logical_bytes == global_largest_folder_logical
                && idx < global_largest_folder_idx);
        if better {
            global_largest_folder_idx = idx;
            global_largest_folder_primary = primary;
            global_largest_folder_logical = node.logical_bytes;
        }
    };

    let mut scratch_bytes = ext_cats.capacity() * std::mem::size_of::<u8>();

    if category_filter < 0 {
        // Unfiltered ("All") mode: single linear pass over nodes, zero directory scratch!
        for (idx, node) in tree.nodes.iter().enumerate() {
            if (idx & 2047) == 0 && is_cancelled() {
                return None;
            }
            let primary = node_metric_bytes(node, use_allocated);
            if node.is_dir() {
                if idx != 0 && (primary > 0 || node.logical_bytes > 0) {
                    let idx_u32 = idx as u32;
                    consider_global_largest_folder(idx_u32, node);
                    if largest_folder_heap.len() < limit || primary >= min_folder_primary {
                        push_top_k_folder(
                            &mut largest_folder_heap,
                            limit,
                            RankedFolderCandidate {
                                primary_bytes: primary,
                                entry: folder_entry_from_node(idx_u32, node),
                            },
                            &mut min_folder_primary,
                        );
                    }
                }
                continue;
            }
            if primary > 0 || node.logical_bytes > 0 {
                let idx_u32 = idx as u32;
                if largest_file_heap.len() < limit || primary >= min_file_primary {
                    push_top_k_node(
                        &mut largest_file_heap,
                        limit,
                        RankedNodeCandidate {
                            primary_bytes: primary,
                            logical_bytes: node.logical_bytes,
                            node_idx: idx_u32,
                        },
                        &mut min_file_primary,
                    );
                }
                if primary >= K_RECENT_LARGE_MIN_BYTES
                    && node.modified_time >= recent_cutoff_ft
                    && (recent_large_heap.len() < limit || primary >= min_recent_primary)
                {
                    push_top_k_node(
                        &mut recent_large_heap,
                        limit,
                        RankedNodeCandidate {
                            primary_bytes: primary,
                            logical_bytes: node.logical_bytes,
                            node_idx: idx_u32,
                        },
                        &mut min_recent_primary,
                    );
                }
            }
        }
    } else if (category_filter as usize) < cat_count && tree.nodes[0].is_dir() {
        // Filtered mode: single-pass forward directory BFS (walks every child range ONCE)
        // followed by a directory-only reverse rollup using strictly O(D) scratch.
        let target_cat = category_filter as u8;
        let est_dirs = (tree.nodes[0].folder_count as usize)
            .saturating_add(1)
            .min(node_count)
            .max(16);
        let mut bfs_dirs: Vec<BfsDir> = Vec::with_capacity(est_dirs);
        let mut dir_accums: Vec<FolderAccum> = Vec::with_capacity(est_dirs);

        bfs_dirs.push(BfsDir {
            node_idx: 0,
            first_child_dir: 0,
            child_dir_count: 0,
        });
        dir_accums.push(FolderAccum::default());

        let mut cursor = 0usize;
        while cursor < bfs_dirs.len() {
            if (cursor & 511) == 0 && is_cancelled() {
                return None;
            }
            let dir_node_idx = bfs_dirs[cursor].node_idx;
            let dir_node = &tree.nodes[dir_node_idx as usize];
            consider_global_largest_folder(dir_node_idx, dir_node);

            let first_child_dir = bfs_dirs.len() as u32;
            let mut local_accum = FolderAccum::default();

            if dir_node.child_count > 0 {
                let s = dir_node.first_child_idx as usize;
                let e = s
                    .saturating_add(dir_node.child_count as usize)
                    .min(node_count);
                for (c, child) in tree.nodes[s..e].iter().enumerate() {
                    let child_idx = (s + c) as u32;
                    if child.is_dir() {
                        if bfs_dirs.len() < node_count {
                            bfs_dirs.push(BfsDir {
                                node_idx: child_idx,
                                first_child_dir: 0,
                                child_dir_count: 0,
                            });
                            dir_accums.push(FolderAccum::default());
                        }
                        continue;
                    }
                    if effective_cat(child) != target_cat {
                        continue;
                    }
                    local_accum.add_file(child);
                    let primary = node_metric_bytes(child, use_allocated);
                    if primary > 0 || child.logical_bytes > 0 {
                        if largest_file_heap.len() < limit || primary >= min_file_primary {
                            push_top_k_node(
                                &mut largest_file_heap,
                                limit,
                                RankedNodeCandidate {
                                    primary_bytes: primary,
                                    logical_bytes: child.logical_bytes,
                                    node_idx: child_idx,
                                },
                                &mut min_file_primary,
                            );
                        }
                        if primary >= K_RECENT_LARGE_MIN_BYTES
                            && child.modified_time >= recent_cutoff_ft
                            && (recent_large_heap.len() < limit || primary >= min_recent_primary)
                        {
                            push_top_k_node(
                                &mut recent_large_heap,
                                limit,
                                RankedNodeCandidate {
                                    primary_bytes: primary,
                                    logical_bytes: child.logical_bytes,
                                    node_idx: child_idx,
                                },
                                &mut min_recent_primary,
                            );
                        }
                    }
                }
            }

            let child_dir_count = (bfs_dirs.len() as u32).saturating_sub(first_child_dir);
            bfs_dirs[cursor].first_child_dir = first_child_dir;
            bfs_dirs[cursor].child_dir_count = child_dir_count;
            dir_accums[cursor] = local_accum;
            cursor += 1;
        }

        scratch_bytes += bfs_dirs.capacity() * std::mem::size_of::<BfsDir>()
            + dir_accums.capacity() * std::mem::size_of::<FolderAccum>();

        // Reverse directory-only rollup (touches only D directories, zero file re-walks).
        for bfs_idx in (0..bfs_dirs.len()).rev() {
            if (bfs_idx & 511) == 0 && is_cancelled() {
                return None;
            }
            let d = bfs_dirs[bfs_idx];
            let mut acc = dir_accums[bfs_idx];
            let cs = d.first_child_dir as usize;
            let ce = cs
                .saturating_add(d.child_dir_count as usize)
                .min(dir_accums.len());
            for child_acc in &dir_accums[cs..ce] {
                acc.merge_child(child_acc);
            }
            dir_accums[bfs_idx] = acc;

            if d.node_idx != 0 && acc.file_count > 0 {
                let coverage = acc.coverage();
                let est_alloc = acc.effective_allocated();
                let entry = RankedFolderEntry {
                    node_idx: d.node_idx,
                    logical_bytes: acc.logical_bytes,
                    allocated_bytes: acc.measured_allocated_bytes,
                    estimated_allocated_bytes: est_alloc,
                    allocation_coverage: coverage,
                    identity_uncertain: (acc.flags & K_ACCUM_IDENTITY_UNCERTAIN) != 0,
                    is_partial: tree.nodes[d.node_idx as usize].is_partial(),
                    file_count: acc.file_count,
                };
                let primary = entry.metric_bytes(use_allocated);
                if (primary > 0 || entry.logical_bytes > 0)
                    && (largest_folder_heap.len() < limit || primary >= min_folder_primary)
                {
                    push_top_k_folder(
                        &mut largest_folder_heap,
                        limit,
                        RankedFolderCandidate {
                            primary_bytes: primary,
                            entry,
                        },
                        &mut min_folder_primary,
                    );
                }
            }
        }
    }

    if is_cancelled() {
        return None;
    }

    // Build top-K extensions via bounded min-heap (zero full copy of extension_breakdown!)
    // and metric-sorted category breakdown for the committed ruleset.
    let mut ext_heap = BinaryHeap::with_capacity(limit + 1);
    let mut min_ext_primary = 0u64;

    let category_breakdown = if !tree.extension_breakdown.is_empty() {
        let mut cat_totals: Vec<CategorySummary> = (0..cat_count)
            .map(|c| {
                let cat = c as u8;
                CategorySummary {
                    category_index: cat,
                    id: ruleset.category_id(cat).to_owned(),
                    label: ruleset.category_label(cat).to_owned(),
                    ..Default::default()
                }
            })
            .collect();
        let mut cat_cov_flags = vec![(false, false); cat_count];

        for ext in &tree.extension_breakdown {
            if ext.file_count == 0 {
                continue;
            }
            let cat = if use_ruleset_ext_map {
                ext_cats
                    .get(usize::from(ext.ext_id))
                    .copied()
                    .unwrap_or(K_STORAGE_CATEGORY_OTHER)
            } else if usize::from(ext.category_index) < cat_count {
                ext.category_index
            } else {
                K_STORAGE_CATEGORY_OTHER
            };

            let mut adjusted_ext = *ext;
            adjusted_ext.category_index = cat;

            if category_filter < 0 || cat == category_filter as u8 {
                let primary = if use_allocated {
                    adjusted_ext.effective_allocated_bytes()
                } else {
                    adjusted_ext.logical_bytes
                };
                if ext_heap.len() < limit || primary >= min_ext_primary {
                    push_top_k_ext(
                        &mut ext_heap,
                        limit,
                        RankedExtCandidate {
                            primary_bytes: primary,
                            summary: adjusted_ext,
                        },
                        &mut min_ext_primary,
                    );
                }
            }

            if use_ruleset_ext_map {
                let ci = usize::from(cat);
                let cs = &mut cat_totals[ci];
                cs.logical_bytes = cs.logical_bytes.saturating_add(ext.logical_bytes);
                cs.allocated_bytes = cs.allocated_bytes.saturating_add(ext.allocated_bytes);
                cs.estimated_allocated_bytes = cs
                    .estimated_allocated_bytes
                    .saturating_add(ext.effective_allocated_bytes());
                cs.file_count = cs.file_count.saturating_add(ext.file_count);
                cs.shared_alias_count =
                    cs.shared_alias_count.saturating_add(ext.shared_alias_count);
                cs.identity_uncertain |= ext.identity_uncertain;
                match ext.allocation_coverage {
                    AllocationCoverage::Exact => cat_cov_flags[ci].0 = true,
                    AllocationCoverage::Partial => {
                        cat_cov_flags[ci].0 = true;
                        cat_cov_flags[ci].1 = true;
                    }
                    AllocationCoverage::Unknown => cat_cov_flags[ci].1 = true,
                }
            }
        }

        let mut cats: Vec<CategorySummary> = if use_ruleset_ext_map {
            for (cs, &(has_known, has_unknown)) in cat_totals.iter_mut().zip(cat_cov_flags.iter()) {
                if cs.file_count > 0 {
                    cs.allocation_coverage = resolve_coverage(has_known, has_unknown);
                }
            }
            cat_totals
                .into_iter()
                .filter(|cs| cs.file_count > 0)
                .collect()
        } else {
            tree.category_breakdown
                .iter()
                .filter(|cs| cs.file_count > 0)
                .cloned()
                .collect()
        };

        cats.sort_unstable_by(|a, b| {
            let ma = if use_allocated {
                a.effective_allocated_bytes()
            } else {
                a.logical_bytes
            };
            let mb = if use_allocated {
                b.effective_allocated_bytes()
            } else {
                b.logical_bytes
            };
            mb.cmp(&ma)
                .then_with(|| b.logical_bytes.cmp(&a.logical_bytes))
                .then_with(|| b.file_count.cmp(&a.file_count))
                .then_with(|| a.category_index.cmp(&b.category_index))
        });
        cats
    } else {
        Vec::new()
    };

    Some(StorageRankingSnapshot {
        key: None,
        largest_files: drain_top_k_nodes(largest_file_heap),
        largest_folders: drain_top_k_folders(largest_folder_heap),
        recent_large_files: drain_top_k_nodes(recent_large_heap),
        extensions: drain_top_k_exts(ext_heap),
        category_breakdown,
        largest_folder_node_idx: global_largest_folder_idx,
        scratch_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::tree::{
        K_STORAGE_CATEGORY_CODE, K_STORAGE_CATEGORY_DOCUMENTS, K_STORAGE_CATEGORY_VIDEOS,
        K_STORAGE_FLAG_ALLOCATED_KNOWN, K_STORAGE_FLAG_DIR, K_STORAGE_FLAG_HARD_LINK_ALIAS,
        K_STORAGE_FLAG_PARTIAL, K_STORAGE_FLAG_SPARSE_OR_COMPRESSED,
    };

    /// Independent full-sort reference oracle (no heaps, no BFS scratch optimizations,
    /// no precomputed top-K caps).
    fn full_sort_oracle(
        tree: &StorageTree,
        ruleset: &StorageCategoryRuleset,
        category_filter: i8,
        use_allocated: bool,
        limit: usize,
    ) -> StorageRankingSnapshot {
        let cat_count = ruleset.category_count().clamp(1, K_MAX_STORAGE_CATEGORIES);
        let use_ruleset_ext_map = !ruleset.is_default() || tree.category_ruleset_revision != 0;
        let effective_cat = |n: &StorageNode| -> u8 {
            if use_ruleset_ext_map {
                ruleset.classify_extension(tree.extension_of(n.ext_id))
            } else if usize::from(n.category_index) < cat_count {
                n.category_index
            } else {
                K_STORAGE_CATEGORY_OTHER
            }
        };

        // 1. All eligible files & recent large files via full Vec + sort.
        let mut all_files: Vec<(u64, u64, u32)> = Vec::new();
        let mut all_recent: Vec<(u64, u64, u32)> = Vec::new();
        for (idx, n) in tree.nodes.iter().enumerate() {
            if n.is_dir() {
                continue;
            }
            let cat = effective_cat(n);
            if category_filter >= 0 && cat != category_filter as u8 {
                continue;
            }
            let primary = node_metric_bytes(n, use_allocated);
            if primary > 0 || n.logical_bytes > 0 {
                all_files.push((primary, n.logical_bytes, idx as u32));
                if primary >= K_RECENT_LARGE_MIN_BYTES && n.modified_time >= tree.recent_cutoff_ft {
                    all_recent.push((primary, n.logical_bytes, idx as u32));
                }
            }
        }
        let sort_nodes = |v: &mut Vec<(u64, u64, u32)>| {
            v.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| b.1.cmp(&a.1))
                    .then_with(|| a.2.cmp(&b.2))
            });
            v.truncate(limit);
        };
        sort_nodes(&mut all_files);
        sort_nodes(&mut all_recent);

        // 2. All eligible folders via independent recursive subtree walk + full sort.
        fn walk_dir(
            tree: &StorageTree,
            dir_idx: usize,
            target_cat: i8,
            effective_cat: &impl Fn(&StorageNode) -> u8,
            acc: &mut FolderAccum,
        ) {
            let dir = &tree.nodes[dir_idx];
            if dir.child_count == 0 {
                return;
            }
            let s = dir.first_child_idx as usize;
            let e = s
                .saturating_add(dir.child_count as usize)
                .min(tree.nodes.len());
            for c in s..e {
                let child = &tree.nodes[c];
                if child.is_dir() {
                    walk_dir(tree, c, target_cat, effective_cat, acc);
                } else if target_cat < 0 || effective_cat(child) == target_cat as u8 {
                    acc.add_file(child);
                }
            }
        }

        let mut all_folders: Vec<(u64, RankedFolderEntry)> = Vec::new();
        let mut global_folders: Vec<(u64, u64, u32)> = Vec::new();
        for (idx, n) in tree.nodes.iter().enumerate() {
            if !n.is_dir() || idx == 0 {
                continue;
            }
            let gp = node_metric_bytes(n, use_allocated);
            if gp > 0 || n.logical_bytes > 0 {
                global_folders.push((gp, n.logical_bytes, idx as u32));
            }
            let entry = if category_filter < 0 {
                folder_entry_from_node(idx as u32, n)
            } else {
                let mut acc = FolderAccum::default();
                walk_dir(tree, idx, category_filter, &effective_cat, &mut acc);
                if acc.file_count == 0 {
                    continue;
                }
                RankedFolderEntry {
                    node_idx: idx as u32,
                    logical_bytes: acc.logical_bytes,
                    allocated_bytes: acc.measured_allocated_bytes,
                    estimated_allocated_bytes: acc.effective_allocated(),
                    allocation_coverage: acc.coverage(),
                    identity_uncertain: (acc.flags & K_ACCUM_IDENTITY_UNCERTAIN) != 0,
                    is_partial: n.is_partial(),
                    file_count: acc.file_count,
                }
            };
            let primary = entry.metric_bytes(use_allocated);
            if primary > 0 || entry.logical_bytes > 0 {
                all_folders.push((primary, entry));
            }
        }
        all_folders.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.logical_bytes.cmp(&a.1.logical_bytes))
                .then_with(|| a.1.node_idx.cmp(&b.1.node_idx))
        });
        all_folders.truncate(limit);
        global_folders.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.2.cmp(&b.2))
        });

        // 3. Extensions & category breakdown via full sort.
        let mut all_exts: Vec<ExtensionSummary> = tree
            .extension_breakdown
            .iter()
            .filter(|e| e.file_count > 0)
            .map(|e| {
                let mut copy = *e;
                if use_ruleset_ext_map {
                    copy.category_index = ruleset.classify_extension(tree.extension_of(e.ext_id));
                }
                copy
            })
            .filter(|e| category_filter < 0 || e.category_index == category_filter as u8)
            .collect();
        all_exts.sort_by(|a, b| {
            let pa = if use_allocated {
                a.effective_allocated_bytes()
            } else {
                a.logical_bytes
            };
            let pb = if use_allocated {
                b.effective_allocated_bytes()
            } else {
                b.logical_bytes
            };
            pb.cmp(&pa)
                .then_with(|| b.logical_bytes.cmp(&a.logical_bytes))
                .then_with(|| b.file_count.cmp(&a.file_count))
                .then_with(|| a.ext_id.cmp(&b.ext_id))
        });
        all_exts.truncate(limit);

        StorageRankingSnapshot {
            key: None,
            largest_files: all_files.into_iter().map(|t| t.2).collect(),
            largest_folders: all_folders.into_iter().map(|t| t.1).collect(),
            recent_large_files: all_recent.into_iter().map(|t| t.2).collect(),
            extensions: all_exts,
            category_breakdown: Vec::new(),
            largest_folder_node_idx: global_folders.first().map_or(u32::MAX, |t| t.2),
            scratch_bytes: 0,
        }
    }

    fn build_s4_s5_s6_fixture(now_ft: u64) -> StorageTree {
        let mut tree = StorageTree::new();
        tree.root_path = r"C:\Fixture".to_owned();
        let (r0, rl0) = tree.append_name("Fixture");
        // Root has 4 folders: VideosDir (505 videos), DocsDir (1 doc + unknown ext),
        // SparseDir (sparse logical leader + recent boundary files), PhysDir (allocated leader + ties).
        tree.nodes.push(StorageNode {
            parent_idx: u32::MAX,
            first_child_idx: 1,
            child_count: 4,
            name_offset: r0,
            name_len: rl0,
            flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..Default::default()
        });
        let ext_mp4 = tree.intern_extension(".mp4");
        let ext_pdf = tree.intern_extension(".pdf");
        let ext_rs = tree.intern_extension(".rs");
        let ext_xyz = tree.intern_extension(".xyzzy");
        let ext_bin = tree.intern_extension(".bin");

        let d1_start = 5u32;
        let d2_start = d1_start + 505;
        let d3_start = d2_start + 3;
        let d4_start = d3_start + 5;
        for (name, start, count, extra_flags) in [
            ("VideosDir", d1_start, 505u32, 0u8),
            ("DocsDir", d2_start, 3, K_STORAGE_FLAG_PARTIAL),
            ("SparseDir", d3_start, 5, 0),
            ("PhysDir", d4_start, 4, 0),
        ] {
            let (o, l) = tree.append_name(name);
            tree.nodes.push(StorageNode {
                parent_idx: 0,
                first_child_idx: start,
                child_count: count,
                name_offset: o,
                name_len: l,
                flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN | extra_flags,
                ..Default::default()
            });
        }

        let cutoff = now_ft - K_THIRTY_DAYS_FILETIME;

        // 505 larger videos (> 500 global cap)
        for i in 0..505u64 {
            let (o, l) = tree.append_name(&format!("vid_{i:04}.mp4"));
            let sz = 25_000_000 + (i / 2) * 4096; // deliberate adjacent ties!
            tree.nodes.push(StorageNode {
                parent_idx: 1,
                name_offset: o,
                name_len: l,
                ext_id: ext_mp4,
                category_index: K_STORAGE_CATEGORY_VIDEOS,
                flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
                logical_bytes: sz,
                allocated_bytes: sz,
                estimated_allocated_bytes: sz,
                modified_time: if i < 250 { now_ft } else { cutoff - 10 },
                ..Default::default()
            });
        }

        // DocsDir: 1 doc below top-500 cutoff, 1 unknown-allocation doc, 1 unknown extension file
        for (name, ext, cat, log_b, alloc_b, flags, mtime) in [
            (
                "report.pdf",
                ext_pdf,
                K_STORAGE_CATEGORY_DOCUMENTS,
                15_000_000u64,
                15_000_000u64,
                K_STORAGE_FLAG_ALLOCATED_KNOWN,
                cutoff, // exact 30-day boundary -> included!
            ),
            (
                "draft.pdf",
                ext_pdf,
                K_STORAGE_CATEGORY_DOCUMENTS,
                14_000_000,
                0,
                0,          // unknown allocation -> estimated 14 MB!
                cutoff - 1, // 1 tick too old -> excluded from RecentLarge!
            ),
            (
                "mystery.xyzzy",
                ext_xyz,
                K_STORAGE_CATEGORY_OTHER,
                11_000_000,
                11_000_000,
                K_STORAGE_FLAG_ALLOCATED_KNOWN,
                now_ft,
            ),
        ] {
            let (o, l) = tree.append_name(name);
            tree.nodes.push(StorageNode {
                parent_idx: 2,
                name_offset: o,
                name_len: l,
                ext_id: ext,
                category_index: cat,
                flags,
                logical_bytes: log_b,
                allocated_bytes: alloc_b,
                estimated_allocated_bytes: if (flags & K_STORAGE_FLAG_ALLOCATED_KNOWN) != 0 {
                    alloc_b
                } else {
                    log_b
                },
                modified_time: mtime,
                ..Default::default()
            });
        }

        // SparseDir: sparse logical leader (200 MB logical / 4 KB alloc), recent sparse 12 MB/4 KB,
        // hard-link alias (30 MB logical / 0 alloc), and 2 tied code files.
        for (name, ext, cat, log_b, alloc_b, flags, mtime) in [
            (
                "sparse_leader.bin",
                ext_bin,
                K_STORAGE_CATEGORY_CODE,
                200_000_000u64,
                4_096u64,
                K_STORAGE_FLAG_ALLOCATED_KNOWN | K_STORAGE_FLAG_SPARSE_OR_COMPRESSED,
                now_ft,
            ),
            (
                "recent_sparse.rs",
                ext_rs,
                K_STORAGE_CATEGORY_CODE,
                12_000_000,
                4_096,
                K_STORAGE_FLAG_ALLOCATED_KNOWN | K_STORAGE_FLAG_SPARSE_OR_COMPRESSED,
                now_ft,
            ),
            (
                "shared_alias.rs",
                ext_rs,
                K_STORAGE_CATEGORY_CODE,
                30_000_000,
                0,
                K_STORAGE_FLAG_ALLOCATED_KNOWN | K_STORAGE_FLAG_HARD_LINK_ALIAS,
                now_ft,
            ),
            (
                "tie_a.rs",
                ext_rs,
                K_STORAGE_CATEGORY_CODE,
                18_000_000,
                18_000_000,
                K_STORAGE_FLAG_ALLOCATED_KNOWN,
                now_ft,
            ),
            (
                "tie_b.rs",
                ext_rs,
                K_STORAGE_CATEGORY_CODE,
                18_000_000,
                18_000_000,
                K_STORAGE_FLAG_ALLOCATED_KNOWN,
                now_ft,
            ),
        ] {
            let (o, l) = tree.append_name(name);
            tree.nodes.push(StorageNode {
                parent_idx: 3,
                name_offset: o,
                name_len: l,
                ext_id: ext,
                category_index: cat,
                flags,
                logical_bytes: log_b,
                allocated_bytes: alloc_b,
                estimated_allocated_bytes: alloc_b,
                modified_time: mtime,
                ..Default::default()
            });
        }

        // PhysDir: allocated leader (90 MB physical) + padded file (9 MB logical / 12 MB allocated)
        // + 2 tied files.
        for (name, ext, cat, log_b, alloc_b, mtime) in [
            (
                "physical_leader.bin",
                ext_bin,
                K_STORAGE_CATEGORY_CODE,
                90_000_000u64,
                90_000_000u64,
                now_ft,
            ),
            (
                "prealloc_recent.rs",
                ext_rs,
                K_STORAGE_CATEGORY_CODE,
                9_000_000,  // < 10 MiB logical (excluded from RecentLarge under Size)
                12_000_000, // >= 10 MiB allocated (included in RecentLarge under On Disk!)
                now_ft,
            ),
            (
                "phys_tie_1.rs",
                ext_rs,
                K_STORAGE_CATEGORY_CODE,
                18_000_000,
                18_000_000,
                now_ft,
            ),
            (
                "phys_tie_2.rs",
                ext_rs,
                K_STORAGE_CATEGORY_CODE,
                18_000_000,
                18_000_000,
                cutoff - 1,
            ),
        ] {
            let (o, l) = tree.append_name(name);
            tree.nodes.push(StorageNode {
                parent_idx: 4,
                name_offset: o,
                name_len: l,
                ext_id: ext,
                category_index: cat,
                flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
                logical_bytes: log_b,
                allocated_bytes: alloc_b,
                estimated_allocated_bytes: alloc_b,
                modified_time: mtime,
                ..Default::default()
            });
        }

        tree.finalize_rollups_at(false, now_ft);
        tree
    }

    #[test]
    fn s4_s5_s6_full_sort_oracle_matches_every_filter_metric_and_custom_ruleset() {
        let now_ft = 134_100_000_000_000_000u64;
        let tree = build_s4_s5_s6_fixture(now_ft);
        let default_rs = StorageCategoryRuleset::from_defaults(0);

        // Custom ruleset with duplicate extension precedence (last-defined wins) + unknown -> Other.
        let custom_rs = StorageCategoryRuleset::from_settings(
            &[
                ("Videos".to_owned(), ".mp4".to_owned()),
                ("LegacyCode".to_owned(), ".rs;.bin".to_owned()),
                ("RustAndBins".to_owned(), "RS ; .BIN".to_owned()), // overrides LegacyCode!
                ("Research".to_owned(), ".pdf".to_owned()),
            ],
            1,
        );
        assert_eq!(
            custom_rs.classify_extension(".rs"),
            custom_rs.find_category_index("RustAndBins").unwrap(),
            "last-defined category must win on duplicate extensions"
        );
        assert_eq!(
            custom_rs.classify_extension(".xyzzy"),
            K_STORAGE_CATEGORY_OTHER,
            "unknown extensions must map to Other (0)"
        );

        for ruleset in [&default_rs, &custom_rs] {
            let max_cat = ruleset.category_count() as i8;
            for cat_filter in -1..max_cat {
                for use_alloc in [false, true] {
                    let got = compute_storage_ranking_snapshot(
                        &tree,
                        ruleset,
                        cat_filter,
                        use_alloc,
                        K_DEFAULT_RANKING_LIMIT,
                    );
                    let expected = full_sort_oracle(
                        &tree,
                        ruleset,
                        cat_filter,
                        use_alloc,
                        K_DEFAULT_RANKING_LIMIT,
                    );
                    assert_eq!(
                        got.largest_files,
                        expected.largest_files,
                        "largest_files mismatch rev={} cat={cat_filter} alloc={use_alloc}",
                        ruleset.revision()
                    );
                    assert_eq!(
                        got.largest_folders,
                        expected.largest_folders,
                        "largest_folders mismatch rev={} cat={cat_filter} alloc={use_alloc}",
                        ruleset.revision()
                    );
                    assert_eq!(
                        got.recent_large_files,
                        expected.recent_large_files,
                        "recent_large_files mismatch rev={} cat={cat_filter} alloc={use_alloc}",
                        ruleset.revision()
                    );
                    assert_eq!(
                        got.extensions,
                        expected.extensions,
                        "extensions mismatch rev={} cat={cat_filter} alloc={use_alloc}",
                        ruleset.revision()
                    );
                    assert_eq!(
                        got.largest_folder_node_idx,
                        expected.largest_folder_node_idx,
                        "largest_folder_node_idx mismatch rev={} cat={cat_filter} alloc={use_alloc}",
                        ruleset.revision()
                    );
                }
            }
        }

        // Explicit S4 check: report.pdf leads Documents despite 505 larger videos!
        let docs_snap = compute_storage_ranking_snapshot(
            &tree,
            &default_rs,
            K_STORAGE_CATEGORY_DOCUMENTS as i8,
            false,
            K_DEFAULT_RANKING_LIMIT,
        );
        assert_eq!(docs_snap.largest_files.len(), 2);
        assert_eq!(tree.name_of(docs_snap.largest_files[0]), "report.pdf");
        assert_eq!(docs_snap.recent_large_files.len(), 1);
        assert_eq!(tree.name_of(docs_snap.recent_large_files[0]), "report.pdf");
        // Verify independent logical vs measured vs estimated on partial/mixed DocsDir folder!
        assert_eq!(docs_snap.largest_folders.len(), 1);
        let docs_dir = docs_snap.largest_folders[0];
        assert_eq!(docs_dir.logical_bytes, 29_000_000);
        assert_eq!(docs_dir.allocated_bytes, 15_000_000);
        assert_eq!(docs_dir.estimated_allocated_bytes, 29_000_000);
        assert_eq!(docs_dir.allocation_coverage, AllocationCoverage::Partial);
        assert!(docs_dir.is_partial);

        // Explicit S5 check: sparse leader vs physical leader trade places on metric toggle!
        let code_logical = compute_storage_ranking_snapshot(
            &tree,
            &default_rs,
            K_STORAGE_CATEGORY_CODE as i8,
            false,
            K_DEFAULT_RANKING_LIMIT,
        );
        let code_alloc = compute_storage_ranking_snapshot(
            &tree,
            &default_rs,
            K_STORAGE_CATEGORY_CODE as i8,
            true,
            K_DEFAULT_RANKING_LIMIT,
        );
        assert_eq!(
            tree.name_of(code_logical.largest_files[0]),
            "sparse_leader.bin"
        );
        assert_eq!(
            tree.name_of(code_alloc.largest_files[0]),
            "physical_leader.bin"
        );
        assert_eq!(
            tree.name_of(code_logical.largest_folders[0].node_idx),
            "SparseDir"
        );
        assert_eq!(
            tree.name_of(code_alloc.largest_folders[0].node_idx),
            "PhysDir"
        );
        // RecentLarge evaluates 10 MiB threshold under active metric:
        // prealloc_recent.rs (9 MB logical / 12 MB allocated) enters under On Disk!
        assert!(
            !code_logical
                .recent_large_files
                .iter()
                .any(|&idx| tree.name_of(idx) == "prealloc_recent.rs")
        );
        assert!(
            code_alloc
                .recent_large_files
                .iter()
                .any(|&idx| tree.name_of(idx) == "prealloc_recent.rs")
        );
        // recent_sparse.rs (12 MB logical / 4 KB allocated) exits under On Disk!
        assert!(
            code_logical
                .recent_large_files
                .iter()
                .any(|&idx| tree.name_of(idx) == "recent_sparse.rs")
        );
        assert!(
            !code_alloc
                .recent_large_files
                .iter()
                .any(|&idx| tree.name_of(idx) == "recent_sparse.rs")
        );
    }

    #[test]
    fn s6_ruleset_caps_at_max_categories_and_reclassifies_in_memory() {
        let mut raw = Vec::new();
        for i in 0..80usize {
            raw.push((format!("Cat{i}"), format!(".ext{i}")));
        }
        let rs = StorageCategoryRuleset::from_settings(&raw, 42);
        assert_eq!(rs.category_count(), K_MAX_STORAGE_CATEGORIES);
        assert_eq!(rs.classify_extension(".ext0"), 1);
        assert_eq!(
            rs.classify_extension(".ext62"),
            (K_MAX_STORAGE_CATEGORIES - 1) as u8
        );
        assert_eq!(
            rs.classify_extension(".ext63"),
            K_STORAGE_CATEGORY_OTHER,
            "categories beyond max cap fall back cleanly to Other"
        );

        let now_ft = 134_100_000_000_000_000u64;
        let mut tree = build_s4_s5_s6_fixture(now_ft);
        let custom =
            StorageCategoryRuleset::from_settings(&[("Research".to_owned(), ".pdf".to_owned())], 7);
        tree.reclassify_with_ruleset(&custom, false);
        assert_eq!(tree.category_ruleset_revision, 7);
        assert_eq!(tree.category_label_for(1), "Research");
        assert!(
            tree.category_breakdown
                .iter()
                .any(|c| c.label == "Research" && c.file_count == 2)
        );
    }

    #[test]
    fn rules_that_no_file_name_can_match_are_found() {
        assert!(unmatchable_rule_extensions(".jpg; PNG;;\u{e9}t\u{e9};").is_empty());
        let long = format!(".{}", "x".repeat(40));
        assert_eq!(
            unmatchable_rule_extensions(&format!("gz;.tar.gz;d.ts;a b;{long}")),
            [".tar.gz", "d.ts", "a b", long.as_str()]
        );
    }

    #[test]
    fn s7_ranking_cancellable_and_scratch_scales_with_directories_not_nodes() {
        let mut tree = StorageTree::new();
        tree.root_path = r"C:\Big".to_owned();
        let (r0, rl0) = tree.append_name("Big");
        let num_dirs = 100usize;
        let files_per_dir = 100usize; // 10,101 nodes, only 101 dirs
        tree.nodes.push(StorageNode {
            parent_idx: u32::MAX,
            first_child_idx: 1,
            child_count: num_dirs as u32,
            name_offset: r0,
            name_len: rl0,
            flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..Default::default()
        });
        let base = (1 + num_dirs) as u32;
        for d in 0..num_dirs {
            let (o, l) = tree.append_name(&format!("d{d}"));
            tree.nodes.push(StorageNode {
                parent_idx: 0,
                first_child_idx: base + (d * files_per_dir) as u32,
                child_count: files_per_dir as u32,
                name_offset: o,
                name_len: l,
                flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
                ..Default::default()
            });
        }
        let ext_rs = tree.intern_extension(".rs");
        for d in 0..num_dirs {
            for f in 0..files_per_dir {
                let (o, l) = tree.append_name(&format!("f_{d}_{f}.rs"));
                tree.nodes.push(StorageNode {
                    parent_idx: (1 + d) as u32,
                    name_offset: o,
                    name_len: l,
                    ext_id: ext_rs,
                    category_index: K_STORAGE_CATEGORY_CODE,
                    flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
                    logical_bytes: 4096,
                    allocated_bytes: 4096,
                    estimated_allocated_bytes: 4096,
                    ..Default::default()
                });
            }
        }
        tree.finalize_rollups_at(false, 134_100_000_000_000_000);
        let rs = StorageCategoryRuleset::from_defaults(0);

        // Cancellation returns None immediately.
        assert!(
            compute_storage_ranking_snapshot_cancellable(
                &tree,
                &rs,
                K_STORAGE_CATEGORY_CODE as i8,
                false,
                K_DEFAULT_RANKING_LIMIT,
                || true,
            )
            .is_none()
        );

        let snap = compute_storage_ranking_snapshot(
            &tree,
            &rs,
            K_STORAGE_CATEGORY_CODE as i8,
            false,
            K_DEFAULT_RANKING_LIMIT,
        );
        let per_node_u64_bytes = tree.nodes.len() * std::mem::size_of::<u64>();
        assert!(
            snap.scratch_bytes * 4 < per_node_u64_bytes,
            "directory-sized scratch ({}) must be far smaller than O(N) per-node u64 array ({})",
            snap.scratch_bytes,
            per_node_u64_bytes
        );
    }
}
