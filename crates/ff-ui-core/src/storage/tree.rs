//! Compact flat-arena storage tree (`StorageTree.h/.cpp`).

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Weak;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::seams::treemap_semantics::treemap_format_size;

use super::ranking::{K_MAX_STORAGE_CATEGORIES, StorageCategoryRuleset};
use super::shared::Shared;

#[derive(Default)]
struct FastExtHasher(u64);

impl Hasher for FastExtHasher {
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

type FastExtMap = HashMap<String, u16, BuildHasherDefault<FastExtHasher>>;

pub const K_STORAGE_FLAG_DIR: u8 = 1 << 0;
pub const K_STORAGE_FLAG_CLOUD_PLACEHOLDER: u8 = 1 << 1;
pub const K_STORAGE_FLAG_ALLOCATED_KNOWN: u8 = 1 << 2;
pub const K_STORAGE_FLAG_PARTIAL: u8 = 1 << 3;
pub const K_STORAGE_FLAG_SPARSE_OR_COMPRESSED: u8 = 1 << 4;
pub const K_STORAGE_FLAG_ALLOCATED_PARTIAL: u8 = 1 << 5;
pub const K_STORAGE_FLAG_HARD_LINK_ALIAS: u8 = 1 << 6;
pub const K_STORAGE_FLAG_IDENTITY_UNCERTAIN: u8 = 1 << 7;

/// Completeness of physical allocation measurements for a node, summary, or scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AllocationCoverage {
    /// No measured allocation data was available (all non-empty items used logical fallback).
    #[default]
    Unknown,
    /// Mixed measured and unknown/fallback allocation items; combined total is an estimate.
    Partial,
    /// Every item in this node/group has verified measured allocation (including known zero).
    Exact,
}

/// Overall scan coverage state, distinguishing a finished worker from a complete listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScanCoverageStatus {
    /// Progressive snapshot emitted while the scan is still running.
    #[default]
    InProgress,
    /// Worker finished and every directory in scope enumerated cleanly.
    Complete,
    /// Worker finished, but one or more directories failed or stopped mid-enumeration.
    Partial,
    /// Scan was cancelled before completing; displayed/cached data is incomplete.
    Cancelled,
    /// Scan terminated due to an error; displayed/cached data is incomplete.
    Failed,
}

/// Stable volume-scoped file identity used to deduplicate physical hard-link storage
/// within a scan scope without collapsing navigable paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct StorageFileIdentity {
    pub volume_id: u64,
    pub file_id_low: u64,
    pub file_id_high: u64,
}

impl StorageFileIdentity {
    #[must_use]
    pub const fn is_valid(&self) -> bool {
        self.volume_id != 0
            && !(self.file_id_low == 0 && self.file_id_high == 0)
            && !(self.file_id_low == u64::MAX && self.file_id_high == u64::MAX)
    }
}

pub const K_STORAGE_CATEGORY_OTHER: u8 = 0;
pub const K_STORAGE_CATEGORY_VIDEOS: u8 = 1;
pub const K_STORAGE_CATEGORY_IMAGES: u8 = 2;
pub const K_STORAGE_CATEGORY_AUDIO: u8 = 3;
pub const K_STORAGE_CATEGORY_DOCUMENTS: u8 = 4;
pub const K_STORAGE_CATEGORY_CODE: u8 = 5;
pub const K_STORAGE_CATEGORY_ARCHIVES: u8 = 6;
pub const K_STORAGE_CATEGORY_APPS: u8 = 7;
pub const K_STORAGE_CATEGORY_VMS: u8 = 8;
pub const K_STORAGE_CATEGORY_GAMES: u8 = 9;
pub const K_STORAGE_CATEGORY_COUNT: usize = 10;

/// Compact flat-arena node representation (64 bytes, 1 cache line).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageNode {
    pub parent_idx: u32,
    pub first_child_idx: u32,
    pub child_count: u32,
    pub name_offset: u32,
    pub name_len: u16,
    pub ext_id: u16,
    /// Category assigned while scanning. Later rule changes do not rewrite nodes; read the
    /// current category through [`StorageTree::file_category`].
    pub category_index: u8,
    pub flags: u8,
    pub logical_bytes: u64,
    /// Measured physical allocated bytes ONLY (excludes logical fallback for unknown files;
    /// zero for unknown-allocation files and for non-charged hard-link aliases).
    pub allocated_bytes: u64,
    /// Combined physical estimate: `allocated_bytes` plus logical fallback for items whose
    /// allocation is unknown. Equal to `allocated_bytes` when allocation coverage is `Exact`.
    pub estimated_allocated_bytes: u64,
    pub file_count: u32,
    pub folder_count: u32,
    pub modified_time: u64,
}

const _: () = assert!(
    std::mem::size_of::<StorageNode>() == 64,
    "StorageNode should stay compact at 64 bytes"
);

impl Default for StorageNode {
    fn default() -> Self {
        Self {
            parent_idx: u32::MAX,
            first_child_idx: 0,
            child_count: 0,
            name_offset: 0,
            name_len: 0,
            ext_id: 0,
            category_index: 0,
            flags: 0,
            logical_bytes: 0,
            allocated_bytes: 0,
            estimated_allocated_bytes: 0,
            file_count: 0,
            folder_count: 0,
            modified_time: 0,
        }
    }
}

impl StorageNode {
    #[must_use]
    pub const fn is_dir(&self) -> bool {
        (self.flags & K_STORAGE_FLAG_DIR) != 0
    }

    #[must_use]
    pub const fn is_cloud_placeholder(&self) -> bool {
        (self.flags & K_STORAGE_FLAG_CLOUD_PLACEHOLDER) != 0
    }

    /// Returns `true` only when allocation is exact (all descendants have measured allocation).
    #[must_use]
    pub const fn is_allocated_known(&self) -> bool {
        (self.flags & K_STORAGE_FLAG_ALLOCATED_KNOWN) != 0
            && (self.flags & K_STORAGE_FLAG_ALLOCATED_PARTIAL) == 0
    }

    #[must_use]
    pub const fn is_allocated_partial(&self) -> bool {
        (self.flags & K_STORAGE_FLAG_ALLOCATED_PARTIAL) != 0
    }

    #[must_use]
    pub const fn allocation_coverage(&self) -> AllocationCoverage {
        if (self.flags & K_STORAGE_FLAG_ALLOCATED_PARTIAL) != 0 {
            AllocationCoverage::Partial
        } else if (self.flags & K_STORAGE_FLAG_ALLOCATED_KNOWN) != 0 {
            AllocationCoverage::Exact
        } else {
            AllocationCoverage::Unknown
        }
    }

    #[must_use]
    pub const fn is_partial(&self) -> bool {
        (self.flags & K_STORAGE_FLAG_PARTIAL) != 0
    }

    #[must_use]
    pub const fn is_sparse_or_compressed(&self) -> bool {
        (self.flags & K_STORAGE_FLAG_SPARSE_OR_COMPRESSED) != 0
    }

    #[must_use]
    pub const fn is_hard_link_alias(&self) -> bool {
        (self.flags & K_STORAGE_FLAG_HARD_LINK_ALIAS) != 0
    }

    #[must_use]
    pub const fn is_identity_uncertain(&self) -> bool {
        (self.flags & K_STORAGE_FLAG_IDENTITY_UNCERTAIN) != 0
    }

    /// Returns `true` when physical allocation is exact, enumeration is complete, and file
    /// identities were verified so shared physical storage is not unverified.
    #[must_use]
    pub const fn is_physical_total_exact(&self) -> bool {
        matches!(self.allocation_coverage(), AllocationCoverage::Exact)
            && !self.is_identity_uncertain()
            && !self.is_partial()
    }

    /// Returns measured allocated bytes when exact, or the combined measured+fallback estimate
    /// when allocation coverage is partial or unknown.
    #[must_use]
    pub const fn effective_allocated_bytes(&self) -> u64 {
        if self.is_allocated_known() {
            self.allocated_bytes
        } else if self.estimated_allocated_bytes != 0 || self.allocated_bytes == 0 {
            self.estimated_allocated_bytes
        } else {
            self.allocated_bytes
        }
    }
}

/// Truthful human-readable physical ("On Disk") size label for a single node.
///
/// Distinguishes known zero (`"0 B"`), non-charged hard-link aliases (`"0 B (shared)"`),
/// unknown allocation (`"Unknown"` / `"~X (est.)"`), mixed/partial estimates (`"~X (est.)"`),
/// unverified hard-link identity totals (`"~X (est.)"`), and partial directory enumeration.
#[must_use]
pub fn format_node_allocated_label(node: &StorageNode) -> String {
    if !node.is_dir() && node.is_hard_link_alias() {
        return "0 B (shared)".to_owned();
    }
    format_summary_allocated_label(
        node.allocated_bytes,
        node.effective_allocated_bytes(),
        node.allocation_coverage(),
        node.is_identity_uncertain(),
        node.is_partial(),
        node.logical_bytes,
    )
}

/// Truthful human-readable physical ("On Disk") size label for an aggregate summary.
#[must_use]
pub fn format_summary_allocated_label(
    measured_bytes: u64,
    estimated_bytes: u64,
    coverage: AllocationCoverage,
    identity_uncertain: bool,
    is_partial: bool,
    logical_bytes: u64,
) -> String {
    match coverage {
        AllocationCoverage::Exact => {
            if identity_uncertain {
                if is_partial {
                    format!("~{} (est., partial)", treemap_format_size(measured_bytes))
                } else {
                    format!("~{} (est.)", treemap_format_size(measured_bytes))
                }
            } else if is_partial {
                format!("{} (partial)", treemap_format_size(measured_bytes))
            } else {
                treemap_format_size(measured_bytes)
            }
        }
        AllocationCoverage::Partial => {
            if is_partial {
                format!("~{} (est., partial)", treemap_format_size(estimated_bytes))
            } else {
                format!("~{} (est.)", treemap_format_size(estimated_bytes))
            }
        }
        AllocationCoverage::Unknown => {
            if estimated_bytes == 0 && logical_bytes == 0 {
                if is_partial {
                    "Unknown (partial)".to_owned()
                } else {
                    "Unknown".to_owned()
                }
            } else {
                let est = if estimated_bytes > 0 {
                    estimated_bytes
                } else {
                    logical_bytes
                };
                if is_partial {
                    format!("~{} (est., partial)", treemap_format_size(est))
                } else {
                    format!("~{} (est.)", treemap_format_size(est))
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExtensionSummary {
    pub ext_id: u16,
    pub category_index: u8,
    pub logical_bytes: u64,
    /// Measured physical allocated bytes only (deduplicated for proven hard links).
    pub allocated_bytes: u64,
    /// Combined physical estimate (measured + logical fallback for unknown allocation).
    pub estimated_allocated_bytes: u64,
    pub allocation_coverage: AllocationCoverage,
    pub identity_uncertain: bool,
    pub file_count: u32,
    pub shared_alias_count: u32,
}

impl ExtensionSummary {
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
    pub const fn is_physical_exact(&self) -> bool {
        matches!(self.allocation_coverage, AllocationCoverage::Exact) && !self.identity_uncertain
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CategorySummary {
    pub category_index: u8,
    pub id: String,
    pub label: String,
    pub logical_bytes: u64,
    /// Measured physical allocated bytes only (deduplicated for proven hard links).
    pub allocated_bytes: u64,
    /// Combined physical estimate (measured + logical fallback for unknown allocation).
    pub estimated_allocated_bytes: u64,
    pub allocation_coverage: AllocationCoverage,
    pub identity_uncertain: bool,
    pub file_count: u32,
    pub shared_alias_count: u32,
}

impl CategorySummary {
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
    pub const fn is_physical_exact(&self) -> bool {
        matches!(self.allocation_coverage, AllocationCoverage::Exact) && !self.identity_uncertain
    }
}

const EXTENSION_CATEGORY_TABLE: &[(&str, u8)] = &[
    (".3ds", K_STORAGE_CATEGORY_GAMES),
    (".3gp", K_STORAGE_CATEGORY_VIDEOS),
    (".7z", K_STORAGE_CATEGORY_ARCHIVES),
    (".aac", K_STORAGE_CATEGORY_AUDIO),
    (".ai", K_STORAGE_CATEGORY_IMAGES),
    (".aif", K_STORAGE_CATEGORY_AUDIO),
    (".aiff", K_STORAGE_CATEGORY_AUDIO),
    (".alac", K_STORAGE_CATEGORY_AUDIO),
    (".ape", K_STORAGE_CATEGORY_AUDIO),
    (".apk", K_STORAGE_CATEGORY_APPS),
    (".appx", K_STORAGE_CATEGORY_APPS),
    (".appxbundle", K_STORAGE_CATEGORY_APPS),
    (".arw", K_STORAGE_CATEGORY_IMAGES),
    (".assets", K_STORAGE_CATEGORY_GAMES),
    (".avhdx", K_STORAGE_CATEGORY_VMS),
    (".avi", K_STORAGE_CATEGORY_VIDEOS),
    (".avif", K_STORAGE_CATEGORY_IMAGES),
    (".ba2", K_STORAGE_CATEGORY_GAMES),
    (".bash", K_STORAGE_CATEGORY_CODE),
    (".bat", K_STORAGE_CATEGORY_APPS),
    (".big", K_STORAGE_CATEGORY_GAMES),
    (".bik", K_STORAGE_CATEGORY_GAMES),
    (".bin", K_STORAGE_CATEGORY_GAMES),
    (".bk2", K_STORAGE_CATEGORY_GAMES),
    (".bmp", K_STORAGE_CATEGORY_IMAGES),
    (".braw", K_STORAGE_CATEGORY_VIDEOS),
    (".bsa", K_STORAGE_CATEGORY_GAMES),
    (".bz2", K_STORAGE_CATEGORY_ARCHIVES),
    (".c", K_STORAGE_CATEGORY_CODE),
    (".cab", K_STORAGE_CATEGORY_ARCHIVES),
    (".cas", K_STORAGE_CATEGORY_GAMES),
    (".cc", K_STORAGE_CATEGORY_CODE),
    (".cfg", K_STORAGE_CATEGORY_CODE),
    (".chd", K_STORAGE_CATEGORY_GAMES),
    (".cjs", K_STORAGE_CATEGORY_CODE),
    (".class", K_STORAGE_CATEGORY_CODE),
    (".cmake", K_STORAGE_CATEGORY_CODE),
    (".cmd", K_STORAGE_CATEGORY_APPS),
    (".com", K_STORAGE_CATEGORY_APPS),
    (".conf", K_STORAGE_CATEGORY_CODE),
    (".cpl", K_STORAGE_CATEGORY_APPS),
    (".cpp", K_STORAGE_CATEGORY_CODE),
    (".cr2", K_STORAGE_CATEGORY_IMAGES),
    (".cr3", K_STORAGE_CATEGORY_IMAGES),
    (".cs", K_STORAGE_CATEGORY_CODE),
    (".csproj", K_STORAGE_CATEGORY_CODE),
    (".css", K_STORAGE_CATEGORY_CODE),
    (".csv", K_STORAGE_CATEGORY_DOCUMENTS),
    (".cue", K_STORAGE_CATEGORY_GAMES),
    (".cxx", K_STORAGE_CATEGORY_CODE),
    (".dart", K_STORAGE_CATEGORY_CODE),
    (".dds", K_STORAGE_CATEGORY_IMAGES),
    (".deb", K_STORAGE_CATEGORY_ARCHIVES),
    (".dll", K_STORAGE_CATEGORY_APPS),
    (".dmg", K_STORAGE_CATEGORY_ARCHIVES),
    (".dng", K_STORAGE_CATEGORY_IMAGES),
    (".doc", K_STORAGE_CATEGORY_DOCUMENTS),
    (".docx", K_STORAGE_CATEGORY_DOCUMENTS),
    (".drv", K_STORAGE_CATEGORY_APPS),
    (".dsf", K_STORAGE_CATEGORY_AUDIO),
    (".dylib", K_STORAGE_CATEGORY_APPS),
    (".ear", K_STORAGE_CATEGORY_ARCHIVES),
    (".eps", K_STORAGE_CATEGORY_IMAGES),
    (".epub", K_STORAGE_CATEGORY_DOCUMENTS),
    (".esd", K_STORAGE_CATEGORY_VMS),
    (".esm", K_STORAGE_CATEGORY_GAMES),
    (".esp", K_STORAGE_CATEGORY_GAMES),
    (".exe", K_STORAGE_CATEGORY_APPS),
    (".exr", K_STORAGE_CATEGORY_IMAGES),
    (".flac", K_STORAGE_CATEGORY_AUDIO),
    (".flv", K_STORAGE_CATEGORY_VIDEOS),
    (".forge", K_STORAGE_CATEGORY_GAMES),
    (".fs", K_STORAGE_CATEGORY_CODE),
    (".gba", K_STORAGE_CATEGORY_GAMES),
    (".gcf", K_STORAGE_CATEGORY_GAMES),
    (".gif", K_STORAGE_CATEGORY_IMAGES),
    (".go", K_STORAGE_CATEGORY_CODE),
    (".gradle", K_STORAGE_CATEGORY_CODE),
    (".graphql", K_STORAGE_CATEGORY_CODE),
    (".gz", K_STORAGE_CATEGORY_ARCHIVES),
    (".h", K_STORAGE_CATEGORY_CODE),
    (".heic", K_STORAGE_CATEGORY_IMAGES),
    (".heif", K_STORAGE_CATEGORY_IMAGES),
    (".hh", K_STORAGE_CATEGORY_CODE),
    (".hpp", K_STORAGE_CATEGORY_CODE),
    (".htm", K_STORAGE_CATEGORY_CODE),
    (".html", K_STORAGE_CATEGORY_CODE),
    (".hxx", K_STORAGE_CATEGORY_CODE),
    (".ico", K_STORAGE_CATEGORY_IMAGES),
    (".ilk", K_STORAGE_CATEGORY_CODE),
    (".img", K_STORAGE_CATEGORY_VMS),
    (".ini", K_STORAGE_CATEGORY_CODE),
    (".inl", K_STORAGE_CATEGORY_CODE),
    (".ipa", K_STORAGE_CATEGORY_APPS),
    (".ipch", K_STORAGE_CATEGORY_CODE),
    (".ipynb", K_STORAGE_CATEGORY_CODE),
    (".iso", K_STORAGE_CATEGORY_VMS),
    (".jar", K_STORAGE_CATEGORY_ARCHIVES),
    (".java", K_STORAGE_CATEGORY_CODE),
    (".jfif", K_STORAGE_CATEGORY_IMAGES),
    (".jpeg", K_STORAGE_CATEGORY_IMAGES),
    (".jpg", K_STORAGE_CATEGORY_IMAGES),
    (".js", K_STORAGE_CATEGORY_CODE),
    (".json", K_STORAGE_CATEGORY_CODE),
    (".jsonc", K_STORAGE_CATEGORY_CODE),
    (".jsx", K_STORAGE_CATEGORY_CODE),
    (".key", K_STORAGE_CATEGORY_DOCUMENTS),
    (".kt", K_STORAGE_CATEGORY_CODE),
    (".kts", K_STORAGE_CATEGORY_CODE),
    (".less", K_STORAGE_CATEGORY_CODE),
    (".lib", K_STORAGE_CATEGORY_CODE),
    (".log", K_STORAGE_CATEGORY_DOCUMENTS),
    (".lua", K_STORAGE_CATEGORY_CODE),
    (".lz4", K_STORAGE_CATEGORY_ARCHIVES),
    (".lzma", K_STORAGE_CATEGORY_ARCHIVES),
    (".m", K_STORAGE_CATEGORY_CODE),
    (".m2ts", K_STORAGE_CATEGORY_VIDEOS),
    (".m4a", K_STORAGE_CATEGORY_AUDIO),
    (".m4v", K_STORAGE_CATEGORY_VIDEOS),
    (".md", K_STORAGE_CATEGORY_DOCUMENTS),
    (".mid", K_STORAGE_CATEGORY_AUDIO),
    (".midi", K_STORAGE_CATEGORY_AUDIO),
    (".mjs", K_STORAGE_CATEGORY_CODE),
    (".mkv", K_STORAGE_CATEGORY_VIDEOS),
    (".mm", K_STORAGE_CATEGORY_CODE),
    (".mobi", K_STORAGE_CATEGORY_DOCUMENTS),
    (".mov", K_STORAGE_CATEGORY_VIDEOS),
    (".mp3", K_STORAGE_CATEGORY_AUDIO),
    (".mp4", K_STORAGE_CATEGORY_VIDEOS),
    (".mpeg", K_STORAGE_CATEGORY_VIDEOS),
    (".mpg", K_STORAGE_CATEGORY_VIDEOS),
    (".msi", K_STORAGE_CATEGORY_APPS),
    (".msix", K_STORAGE_CATEGORY_APPS),
    (".msixbundle", K_STORAGE_CATEGORY_APPS),
    (".msp", K_STORAGE_CATEGORY_APPS),
    (".mst", K_STORAGE_CATEGORY_APPS),
    (".mts", K_STORAGE_CATEGORY_VIDEOS),
    (".mxf", K_STORAGE_CATEGORY_VIDEOS),
    (".n64", K_STORAGE_CATEGORY_GAMES),
    (".ncf", K_STORAGE_CATEGORY_GAMES),
    (".nds", K_STORAGE_CATEGORY_GAMES),
    (".nef", K_STORAGE_CATEGORY_IMAGES),
    (".nsp", K_STORAGE_CATEGORY_GAMES),
    (".numbers", K_STORAGE_CATEGORY_DOCUMENTS),
    (".nupkg", K_STORAGE_CATEGORY_ARCHIVES),
    (".nvram", K_STORAGE_CATEGORY_VMS),
    (".obj", K_STORAGE_CATEGORY_CODE),
    (".ocx", K_STORAGE_CATEGORY_APPS),
    (".odp", K_STORAGE_CATEGORY_DOCUMENTS),
    (".ods", K_STORAGE_CATEGORY_DOCUMENTS),
    (".odt", K_STORAGE_CATEGORY_DOCUMENTS),
    (".ogg", K_STORAGE_CATEGORY_AUDIO),
    (".ogv", K_STORAGE_CATEGORY_VIDEOS),
    (".one", K_STORAGE_CATEGORY_DOCUMENTS),
    (".opus", K_STORAGE_CATEGORY_AUDIO),
    (".ova", K_STORAGE_CATEGORY_VMS),
    (".ovf", K_STORAGE_CATEGORY_VMS),
    (".pages", K_STORAGE_CATEGORY_DOCUMENTS),
    (".pak", K_STORAGE_CATEGORY_GAMES),
    (".pb", K_STORAGE_CATEGORY_CODE),
    (".pch", K_STORAGE_CATEGORY_CODE),
    (".pck", K_STORAGE_CATEGORY_GAMES),
    (".pdb", K_STORAGE_CATEGORY_CODE),
    (".pdf", K_STORAGE_CATEGORY_DOCUMENTS),
    (".php", K_STORAGE_CATEGORY_CODE),
    (".pkg", K_STORAGE_CATEGORY_ARCHIVES),
    (".png", K_STORAGE_CATEGORY_IMAGES),
    (".ppt", K_STORAGE_CATEGORY_DOCUMENTS),
    (".pptx", K_STORAGE_CATEGORY_DOCUMENTS),
    (".proto", K_STORAGE_CATEGORY_CODE),
    (".ps1", K_STORAGE_CATEGORY_APPS),
    (".psd", K_STORAGE_CATEGORY_IMAGES),
    (".psm1", K_STORAGE_CATEGORY_APPS),
    (".pub", K_STORAGE_CATEGORY_DOCUMENTS),
    (".py", K_STORAGE_CATEGORY_CODE),
    (".pyc", K_STORAGE_CATEGORY_CODE),
    (".pyw", K_STORAGE_CATEGORY_CODE),
    (".qcow", K_STORAGE_CATEGORY_VMS),
    (".qcow2", K_STORAGE_CATEGORY_VMS),
    (".r", K_STORAGE_CATEGORY_CODE),
    (".r3d", K_STORAGE_CATEGORY_VIDEOS),
    (".rar", K_STORAGE_CATEGORY_ARCHIVES),
    (".raw", K_STORAGE_CATEGORY_IMAGES),
    (".rb", K_STORAGE_CATEGORY_CODE),
    (".resource", K_STORAGE_CATEGORY_GAMES),
    (".rom", K_STORAGE_CATEGORY_GAMES),
    (".rpf", K_STORAGE_CATEGORY_GAMES),
    (".rpm", K_STORAGE_CATEGORY_ARCHIVES),
    (".rs", K_STORAGE_CATEGORY_CODE),
    (".rtf", K_STORAGE_CATEGORY_DOCUMENTS),
    (".sav", K_STORAGE_CATEGORY_GAMES),
    (".sb", K_STORAGE_CATEGORY_GAMES),
    (".scala", K_STORAGE_CATEGORY_CODE),
    (".scr", K_STORAGE_CATEGORY_APPS),
    (".scss", K_STORAGE_CATEGORY_CODE),
    (".sfc", K_STORAGE_CATEGORY_GAMES),
    (".sh", K_STORAGE_CATEGORY_CODE),
    (".sln", K_STORAGE_CATEGORY_CODE),
    (".smc", K_STORAGE_CATEGORY_GAMES),
    (".so", K_STORAGE_CATEGORY_APPS),
    (".sql", K_STORAGE_CATEGORY_CODE),
    (".svelte", K_STORAGE_CATEGORY_CODE),
    (".svg", K_STORAGE_CATEGORY_IMAGES),
    (".swift", K_STORAGE_CATEGORY_CODE),
    (".swm", K_STORAGE_CATEGORY_VMS),
    (".sys", K_STORAGE_CATEGORY_APPS),
    (".tar", K_STORAGE_CATEGORY_ARCHIVES),
    (".tex", K_STORAGE_CATEGORY_DOCUMENTS),
    (".tga", K_STORAGE_CATEGORY_IMAGES),
    (".tgz", K_STORAGE_CATEGORY_ARCHIVES),
    (".tif", K_STORAGE_CATEGORY_IMAGES),
    (".tiff", K_STORAGE_CATEGORY_IMAGES),
    (".toc", K_STORAGE_CATEGORY_GAMES),
    (".toml", K_STORAGE_CATEGORY_CODE),
    (".ts", K_STORAGE_CATEGORY_CODE),
    (".tsv", K_STORAGE_CATEGORY_DOCUMENTS),
    (".tsx", K_STORAGE_CATEGORY_CODE),
    (".txt", K_STORAGE_CATEGORY_DOCUMENTS),
    (".uasset", K_STORAGE_CATEGORY_GAMES),
    (".ucas", K_STORAGE_CATEGORY_GAMES),
    (".umap", K_STORAGE_CATEGORY_GAMES),
    (".unity3d", K_STORAGE_CATEGORY_GAMES),
    (".upk", K_STORAGE_CATEGORY_GAMES),
    (".utoc", K_STORAGE_CATEGORY_GAMES),
    (".v64", K_STORAGE_CATEGORY_GAMES),
    (".vb", K_STORAGE_CATEGORY_CODE),
    (".vbs", K_STORAGE_CATEGORY_APPS),
    (".vcxproj", K_STORAGE_CATEGORY_CODE),
    (".vdf", K_STORAGE_CATEGORY_GAMES),
    (".vdi", K_STORAGE_CATEGORY_VMS),
    (".vhd", K_STORAGE_CATEGORY_VMS),
    (".vhdx", K_STORAGE_CATEGORY_VMS),
    (".vmdk", K_STORAGE_CATEGORY_VMS),
    (".vmem", K_STORAGE_CATEGORY_VMS),
    (".vmsn", K_STORAGE_CATEGORY_VMS),
    (".vob", K_STORAGE_CATEGORY_VIDEOS),
    (".vpk", K_STORAGE_CATEGORY_GAMES),
    (".vsdx", K_STORAGE_CATEGORY_DOCUMENTS),
    (".vue", K_STORAGE_CATEGORY_CODE),
    (".wad", K_STORAGE_CATEGORY_GAMES),
    (".war", K_STORAGE_CATEGORY_ARCHIVES),
    (".wasm", K_STORAGE_CATEGORY_CODE),
    (".wav", K_STORAGE_CATEGORY_AUDIO),
    (".webm", K_STORAGE_CATEGORY_VIDEOS),
    (".webp", K_STORAGE_CATEGORY_IMAGES),
    (".whl", K_STORAGE_CATEGORY_ARCHIVES),
    (".wim", K_STORAGE_CATEGORY_VMS),
    (".wma", K_STORAGE_CATEGORY_AUDIO),
    (".wmv", K_STORAGE_CATEGORY_VIDEOS),
    (".wsf", K_STORAGE_CATEGORY_APPS),
    (".wv", K_STORAGE_CATEGORY_AUDIO),
    (".xci", K_STORAGE_CATEGORY_GAMES),
    (".xls", K_STORAGE_CATEGORY_DOCUMENTS),
    (".xlsx", K_STORAGE_CATEGORY_DOCUMENTS),
    (".xml", K_STORAGE_CATEGORY_CODE),
    (".xz", K_STORAGE_CATEGORY_ARCHIVES),
    (".yaml", K_STORAGE_CATEGORY_CODE),
    (".yml", K_STORAGE_CATEGORY_CODE),
    (".z64", K_STORAGE_CATEGORY_GAMES),
    (".zig", K_STORAGE_CATEGORY_CODE),
    (".zip", K_STORAGE_CATEGORY_ARCHIVES),
    (".zsh", K_STORAGE_CATEGORY_CODE),
    (".zst", K_STORAGE_CATEGORY_ARCHIVES),
];

const fn str_lt(a: &[u8], b: &[u8]) -> bool {
    let min_len = if a.len() < b.len() { a.len() } else { b.len() };
    let mut i = 0;
    while i < min_len {
        if a[i] != b[i] {
            return a[i] < b[i];
        }
        i += 1;
    }
    a.len() < b.len()
}

const fn is_table_sorted() -> bool {
    let mut i = 1;
    while i < EXTENSION_CATEGORY_TABLE.len() {
        if !str_lt(
            EXTENSION_CATEGORY_TABLE[i - 1].0.as_bytes(),
            EXTENSION_CATEGORY_TABLE[i].0.as_bytes(),
        ) {
            return false;
        }
        i += 1;
    }
    true
}

const _: () = assert!(
    is_table_sorted(),
    "EXTENSION_CATEGORY_TABLE must remain strictly sorted"
);

#[must_use]
pub const fn node_metric_bytes(n: &StorageNode, use_allocated: bool) -> u64 {
    if !use_allocated {
        return n.logical_bytes;
    }
    if n.is_allocated_known() {
        n.allocated_bytes
    } else if n.estimated_allocated_bytes != 0 {
        n.estimated_allocated_bytes
    } else if n.is_hard_link_alias() {
        0
    } else {
        n.logical_bytes
    }
}

#[must_use]
pub fn current_utc_filetime() -> u64 {
    const UNIX_TO_WINDOWS_TICKS: u64 = 116_444_736_000_000_000;
    let Ok(dur) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return UNIX_TO_WINDOWS_TICKS;
    };
    let ticks = dur.as_secs().saturating_mul(10_000_000) + u64::from(dur.subsec_nanos() / 100);
    UNIX_TO_WINDOWS_TICKS.saturating_add(ticks)
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
struct RankedNode {
    primary_bytes: u64,
    logical_bytes: u64,
    node_idx: u32,
}

impl Ord for RankedNode {
    fn cmp(&self, other: &Self) -> Ordering {
        // Min-heap by (primary_bytes desc, logical_bytes desc, node_idx asc)
        other
            .primary_bytes
            .cmp(&self.primary_bytes)
            .then_with(|| other.logical_bytes.cmp(&self.logical_bytes))
            .then_with(|| self.node_idx.cmp(&other.node_idx))
    }
}

impl PartialOrd for RankedNode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[inline]
fn push_top_k(heap: &mut BinaryHeap<RankedNode>, limit: usize, candidate: RankedNode) {
    if heap.len() < limit {
        heap.push(candidate);
        return;
    }
    if let Some(mut top) = heap.peek_mut() {
        let better = (candidate.primary_bytes > top.primary_bytes)
            || (candidate.primary_bytes == top.primary_bytes
                && candidate.logical_bytes > top.logical_bytes)
            || (candidate.primary_bytes == top.primary_bytes
                && candidate.logical_bytes == top.logical_bytes
                && candidate.node_idx < top.node_idx);
        if better {
            *top = candidate;
        }
    }
}

fn drain_top_k_descending(heap: BinaryHeap<RankedNode>) -> Vec<u32> {
    let mut items: Vec<RankedNode> = heap.into_iter().collect();
    items.sort_by(|a, b| {
        b.primary_bytes
            .cmp(&a.primary_bytes)
            .then_with(|| b.logical_bytes.cmp(&a.logical_bytes))
            .then_with(|| a.node_idx.cmp(&b.node_idx))
    });
    items.into_iter().map(|i| i.node_idx).collect()
}

/// Identifies the scanned data of a tree across status and classification changes, without
/// keeping that data alive.
#[derive(Debug, Clone)]
pub struct StorageTreePayload(Weak<Vec<StorageNode>>);

impl StorageTreePayload {
    #[must_use]
    pub fn of(tree: &StorageTree) -> Self {
        Self(Shared::downgrade(&tree.nodes))
    }

    #[must_use]
    pub fn matches(&self, tree: &StorageTree) -> bool {
        Shared::is(&tree.nodes, &self.0)
    }

    #[must_use]
    pub fn is_alive(&self) -> bool {
        self.0.strong_count() > 0
    }
}

impl PartialEq for StorageTreePayload {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}

/// Everything in a tree that follows from the category rules (S9).
///
/// Deriving it reads the extension table and totals, never the nodes, and applying it to a
/// tree shares the result instead of copying it.
#[derive(Debug, Clone)]
pub struct StorageClassification {
    pub ruleset_revision: u64,
    category_labels: Shared<Vec<(String, String)>>,
    ext_categories: Shared<Vec<u8>>,
    extension_breakdown: Shared<Vec<ExtensionSummary>>,
    category_breakdown: Shared<Vec<CategorySummary>>,
}

/// A scanned storage tree.
///
/// Cloning is shallow: all bulk data is copy-on-write and stays shared until modified.
#[derive(Debug, Clone, Default)]
pub struct StorageTree {
    pub root_path: String,
    pub nodes: Shared<Vec<StorageNode>>,
    pub name_pool: Shared<Vec<u16>>,
    pub extensions: Shared<Vec<String>>,
    ext_map: Shared<FastExtMap>,
    pub extension_breakdown: Shared<Vec<ExtensionSummary>>,
    pub category_breakdown: Shared<Vec<CategorySummary>>,
    pub top_largest_files: Shared<Vec<u32>>,
    pub top_largest_folders: Shared<Vec<u32>>,
    pub recent_large_files: Shared<Vec<u32>>,
    /// 30-day cutoff timestamp (Windows FILETIME) captured during `finalize_rollups`.
    pub recent_cutoff_ft: u64,
    /// Revision of the committed [`StorageCategoryRuleset`] used to classify this tree (`0` = defaults).
    pub category_ruleset_revision: u64,
    /// `(id, label)` pairs indexed by `category_index`; empty means built-in defaults (`0..10`).
    pub category_labels: Shared<Vec<(String, String)>>,
    /// Cached `ext_id -> category_index` mapping matching the active classification ruleset.
    pub ext_categories: Shared<Vec<u8>>,
    /// Whether `ext_categories` came from a committed ruleset and overrides the nodes.
    categories_by_extension: bool,
    pub scan_elapsed_ms: u64,
    pub is_partial: bool,
    pub scan_complete: bool,
    pub coverage_status: ScanCoverageStatus,
    pub partial_dir_count: u32,
    pub shared_file_groups: u32,
    pub shared_alias_count: u32,
    pub shared_bytes_saved: u64,
    pub identity_uncertain: bool,
    pub peak_identity_map_bytes: usize,
    pending_file_identities: Vec<(u32, StorageFileIdentity)>,
}

impl StorageTree {
    #[must_use]
    pub fn new() -> Self {
        Self {
            extensions: vec![String::new()].into(),
            ..Default::default()
        }
    }

    /// Registers a volume-scoped file identity for `node_idx` to be deduplicated
    /// deterministically during [`Self::finalize_rollups_at`].
    pub fn register_file_identity(&mut self, node_idx: u32, id: StorageFileIdentity) {
        if id.is_valid() {
            self.pending_file_identities.push((node_idx, id));
        } else if let Some(node) = self.nodes.get_mut(node_idx as usize)
            && !node.is_dir()
        {
            node.flags |= K_STORAGE_FLAG_IDENTITY_UNCERTAIN;
            self.identity_uncertain = true;
        }
    }

    /// Updates this tree's scan coverage state (for example when a scan terminates as
    /// `Cancelled` or `Failed` after an intermediate snapshot was cached or displayed).
    pub fn mark_coverage_status(&mut self, status: ScanCoverageStatus) {
        self.coverage_status = status;
        match status {
            ScanCoverageStatus::Complete => {
                self.scan_complete = true;
                self.is_partial = false;
            }
            ScanCoverageStatus::Partial => {
                self.scan_complete = true;
                self.is_partial = true;
            }
            ScanCoverageStatus::InProgress
            | ScanCoverageStatus::Cancelled
            | ScanCoverageStatus::Failed => {
                self.scan_complete = false;
                self.is_partial = true;
            }
        }
    }

    /// Returns `true` only when the scan finished AND every directory in scope enumerated cleanly.
    #[must_use]
    pub const fn is_listing_complete(&self) -> bool {
        matches!(self.coverage_status, ScanCoverageStatus::Complete)
            && self.scan_complete
            && !self.is_partial
    }

    /// Returns `true` whenever coverage is incomplete (in-progress, partial, cancelled, or failed).
    #[must_use]
    pub const fn has_incomplete_coverage(&self) -> bool {
        !self.is_listing_complete()
    }

    #[must_use]
    pub fn root_allocation_coverage(&self) -> AllocationCoverage {
        self.nodes.first().map_or(
            AllocationCoverage::Unknown,
            StorageNode::allocation_coverage,
        )
    }

    /// Concise human-readable summary of enumeration coverage, allocation exactness,
    /// and shared hard-link attribution for both Disk Map and Storage Analysis views.
    #[must_use]
    pub fn format_coverage_summary(&self) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(3);
        match self.coverage_status {
            ScanCoverageStatus::InProgress => parts.push("Scanning (partial)".to_owned()),
            ScanCoverageStatus::Complete => {
                if self.is_partial {
                    parts.push("Partial coverage".to_owned());
                } else {
                    parts.push("Complete".to_owned());
                }
            }
            ScanCoverageStatus::Partial => {
                if self.partial_dir_count > 0 {
                    parts.push(format!(
                        "Partial ({} {} incomplete)",
                        self.partial_dir_count,
                        if self.partial_dir_count == 1 {
                            "folder"
                        } else {
                            "folders"
                        }
                    ));
                } else {
                    parts.push("Partial coverage".to_owned());
                }
            }
            ScanCoverageStatus::Cancelled => parts.push("Cancelled (incomplete)".to_owned()),
            ScanCoverageStatus::Failed => parts.push("Failed (incomplete)".to_owned()),
        }

        let alloc_cov = self.root_allocation_coverage();
        if alloc_cov != AllocationCoverage::Exact {
            parts.push("Estimated allocation".to_owned());
        } else if self.identity_uncertain {
            parts.push("Estimated physical total (unverified links)".to_owned());
        }

        if self.shared_alias_count > 0 {
            parts.push(format!(
                "{} shared {} deduplicated ({} saved)",
                self.shared_alias_count,
                if self.shared_alias_count == 1 {
                    "link"
                } else {
                    "links"
                },
                treemap_format_size(self.shared_bytes_saved)
            ));
        }

        parts.join(" \u{00B7} ")
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    #[must_use]
    pub fn name_u16_of(&self, node_idx: u32) -> &[u16] {
        let Some(node) = self.nodes.get(node_idx as usize) else {
            return &[];
        };
        let offset = node.name_offset as usize;
        let len = node.name_len as usize;
        if len == 0 || offset > self.name_pool.len() || len > self.name_pool.len() - offset {
            return &[];
        }
        &self.name_pool[offset..offset + len]
    }

    #[must_use]
    pub fn name_of(&self, node_idx: u32) -> String {
        String::from_utf16_lossy(self.name_u16_of(node_idx))
    }

    #[must_use]
    pub fn ancestor_chain(&self, node_idx: u32) -> Vec<u32> {
        let mut chain = Vec::new();
        if (node_idx as usize) >= self.nodes.len() {
            return chain;
        }
        let max_depth = self.nodes.len();
        let mut cur = node_idx;
        while (cur as usize) < self.nodes.len() && chain.len() < max_depth {
            chain.push(cur);
            let parent = self.nodes[cur as usize].parent_idx;
            if parent == u32::MAX || parent == cur {
                break;
            }
            cur = parent;
        }
        chain.reverse();
        chain
    }

    #[must_use]
    pub fn full_path_of(&self, node_idx: u32) -> String {
        if (node_idx as usize) >= self.nodes.len() {
            return String::new();
        }
        if node_idx == 0 {
            return self.root_path.clone();
        }
        let chain = self.ancestor_chain(node_idx);
        if chain.is_empty() {
            return String::new();
        }
        let mut result = self.root_path.clone();
        for idx in chain {
            if idx == 0 {
                continue;
            }
            let seg = self.name_of(idx);
            if seg.is_empty() {
                continue;
            }
            if !result.is_empty() && !result.ends_with('\\') && !result.ends_with('/') {
                result.push('\\');
            }
            result.push_str(&seg);
        }
        result
    }

    #[must_use]
    pub fn metric_bytes(&self, node_idx: u32, use_allocated: bool) -> u64 {
        self.nodes
            .get(node_idx as usize)
            .map_or(0, |n| node_metric_bytes(n, use_allocated))
    }

    #[must_use]
    pub fn extension_of(&self, ext_id: u16) -> &str {
        if ext_id == 0 {
            return "";
        }
        self.extensions
            .get(ext_id as usize)
            .map_or("", String::as_str)
    }

    pub fn append_name_u16(&mut self, units: &[u16]) -> (u32, u16) {
        let max_len = units.len().min(u16::MAX as usize);
        if max_len == 0 || self.name_pool.len() > (u32::MAX as usize).saturating_sub(max_len) {
            return (0, 0);
        }
        let offset = self.name_pool.len() as u32;
        self.name_pool.extend_from_slice(&units[..max_len]);
        (offset, max_len as u16)
    }

    pub fn append_name(&mut self, name: &str) -> (u32, u16) {
        if name.is_empty() {
            return (0, 0);
        }
        let start = self.name_pool.len();
        if name.is_ascii() {
            let bytes = name.as_bytes();
            let max_len = bytes.len().min(u16::MAX as usize);
            if max_len == 0 || start > (u32::MAX as usize).saturating_sub(max_len) {
                return (0, 0);
            }
            self.name_pool
                .extend(bytes[..max_len].iter().map(|&b| u16::from(b)));
            return (start as u32, max_len as u16);
        }
        if start >= u32::MAX as usize {
            return (0, 0);
        }
        let max_room = (u32::MAX as usize - start).min(u16::MAX as usize);
        self.name_pool.extend(name.encode_utf16().take(max_room));
        let added = self.name_pool.len() - start;
        if added == 0 {
            return (0, 0);
        }
        (start as u32, added as u16)
    }

    fn sync_ext_map(&mut self) {
        if self.extensions.is_empty() {
            self.extensions.push(String::new());
        }
        if self.ext_map.len() + 1 < self.extensions.len() {
            for (idx, ext) in self.extensions.iter().enumerate().skip(1) {
                if !ext.is_empty() {
                    self.ext_map.entry(ext.clone()).or_insert(idx as u16);
                }
            }
        }
    }

    pub fn intern_extension(&mut self, ext_lower: &str) -> u16 {
        if ext_lower.is_empty() {
            return 0;
        }
        self.sync_ext_map();
        if let Some(&id) = self.ext_map.get(ext_lower) {
            return id;
        }
        if self.extensions.len() >= u16::MAX as usize {
            return 0;
        }
        let id = self.extensions.len() as u16;
        let owned = ext_lower.to_owned();
        self.ext_map.insert(owned.clone(), id);
        self.extensions.push(owned);
        id
    }

    /// Zero-allocation (on hit) extension interning + classification directly from a UTF-8 file name.
    pub fn intern_extension_for_name(&mut self, file_name: &str) -> (u16, u8) {
        let bytes = file_name.as_bytes();
        let Some(dot) = bytes.iter().rposition(|&b| b == b'.') else {
            return (0, K_STORAGE_CATEGORY_OTHER);
        };
        if dot == 0 || dot + 1 >= bytes.len() {
            return (0, K_STORAGE_CATEGORY_OTHER);
        }
        let raw_ext = &file_name[dot..];
        let ext_bytes = raw_ext.as_bytes();
        if ext_bytes.is_ascii() {
            if ext_bytes.len() > 24
                || ext_bytes
                    .iter()
                    .any(|&b| b == b'\\' || b == b'/' || b == b' ')
            {
                return (0, K_STORAGE_CATEGORY_OTHER);
            }
            let mut stack_buf = [0u8; 24];
            let mut has_upper = false;
            for (dst, &src) in stack_buf.iter_mut().zip(ext_bytes.iter()) {
                let lo = src.to_ascii_lowercase();
                has_upper |= lo != src;
                *dst = lo;
            }
            let ext_lower = if has_upper {
                std::str::from_utf8(&stack_buf[..ext_bytes.len()]).unwrap_or("")
            } else {
                raw_ext
            };
            let ext_id = self.intern_extension(ext_lower);
            let cat = Self::classify_extension(ext_lower);
            return (ext_id, cat);
        }
        let ext_lower = Self::extract_lower_extension(file_name);
        if ext_lower.is_empty() {
            return (0, K_STORAGE_CATEGORY_OTHER);
        }
        let ext_id = self.intern_extension(&ext_lower);
        let cat = Self::classify_extension(&ext_lower);
        (ext_id, cat)
    }

    /// Zero-allocation (on hit) extension interning + classification directly from a UTF-16 file name.
    pub fn intern_extension_for_name_u16(&mut self, units: &[u16]) -> (u16, u8) {
        let Some(dot) = units.iter().rposition(|&u| u == u16::from(b'.')) else {
            return (0, K_STORAGE_CATEGORY_OTHER);
        };
        if dot == 0 || dot + 1 >= units.len() {
            return (0, K_STORAGE_CATEGORY_OTHER);
        }
        let ext_u16 = &units[dot..];
        if ext_u16.len() <= 24 && ext_u16.iter().all(|&u| u <= 0x7F) {
            let mut stack_buf = [0u8; 24];
            for (dst, &u) in stack_buf.iter_mut().zip(ext_u16.iter()) {
                let b = u as u8;
                if b == b'\\' || b == b'/' || b == b' ' {
                    return (0, K_STORAGE_CATEGORY_OTHER);
                }
                *dst = b.to_ascii_lowercase();
            }
            let ext_lower = std::str::from_utf8(&stack_buf[..ext_u16.len()]).unwrap_or("");
            let ext_id = self.intern_extension(ext_lower);
            let cat = Self::classify_extension(ext_lower);
            return (ext_id, cat);
        }
        let owned = String::from_utf16_lossy(ext_u16);
        if owned.chars().count() > 24 || owned.contains(['\\', '/', ' ']) {
            return (0, K_STORAGE_CATEGORY_OTHER);
        }
        let ext_lower = owned.to_lowercase();
        let ext_id = self.intern_extension(&ext_lower);
        let cat = Self::classify_extension(&ext_lower);
        (ext_id, cat)
    }

    #[must_use]
    pub fn extract_lower_extension(file_name: &str) -> String {
        if file_name.is_empty() {
            return String::new();
        }
        let bytes = file_name.as_bytes();
        let Some(dot) = bytes.iter().rposition(|&b| b == b'.') else {
            return String::new();
        };
        if dot == 0 || dot + 1 >= bytes.len() {
            return String::new();
        }
        let ext_slice = &file_name[dot..];
        if ext_slice.is_ascii() {
            if ext_slice.len() > 24
                || ext_slice
                    .as_bytes()
                    .iter()
                    .any(|&b| b == b'\\' || b == b'/' || b == b' ')
            {
                return String::new();
            }
            return ext_slice.to_ascii_lowercase();
        }
        if ext_slice.chars().count() > 24 {
            return String::new();
        }
        if ext_slice.contains(['\\', '/', ' ']) {
            return String::new();
        }
        ext_slice.to_lowercase()
    }

    #[must_use]
    pub fn classify_extension(ext_lower: &str) -> u8 {
        if ext_lower.is_empty() {
            return K_STORAGE_CATEGORY_OTHER;
        }
        let mut stack_buf = [0u8; 32];
        let key = if ext_lower.starts_with('.') {
            ext_lower
        } else {
            let len = ext_lower.len();
            if len + 1 >= stack_buf.len() {
                return K_STORAGE_CATEGORY_OTHER;
            }
            stack_buf[0] = b'.';
            stack_buf[1..1 + len].copy_from_slice(ext_lower.as_bytes());
            match std::str::from_utf8(&stack_buf[..1 + len]) {
                Ok(s) => s,
                Err(_) => return K_STORAGE_CATEGORY_OTHER,
            }
        };
        match EXTENSION_CATEGORY_TABLE.binary_search_by(|&(ext, _)| ext.cmp(key)) {
            Ok(idx) => EXTENSION_CATEGORY_TABLE[idx].1,
            Err(_) => K_STORAGE_CATEGORY_OTHER,
        }
    }

    #[must_use]
    pub const fn category_label(cat: u8) -> &'static str {
        match cat {
            K_STORAGE_CATEGORY_VIDEOS => "Videos",
            K_STORAGE_CATEGORY_IMAGES => "Images",
            K_STORAGE_CATEGORY_AUDIO => "Audio",
            K_STORAGE_CATEGORY_DOCUMENTS => "Documents",
            K_STORAGE_CATEGORY_CODE => "Code",
            K_STORAGE_CATEGORY_ARCHIVES => "Archives",
            K_STORAGE_CATEGORY_APPS => "Apps & Installers",
            K_STORAGE_CATEGORY_VMS => "VMs & Disk Images",
            K_STORAGE_CATEGORY_GAMES => "Games",
            _ => "Other",
        }
    }

    #[must_use]
    pub const fn category_id(cat: u8) -> &'static str {
        match cat {
            K_STORAGE_CATEGORY_VIDEOS => "videos",
            K_STORAGE_CATEGORY_IMAGES => "images",
            K_STORAGE_CATEGORY_AUDIO => "audio",
            K_STORAGE_CATEGORY_DOCUMENTS => "documents",
            K_STORAGE_CATEGORY_CODE => "code",
            K_STORAGE_CATEGORY_ARCHIVES => "archives",
            K_STORAGE_CATEGORY_APPS => "apps",
            K_STORAGE_CATEGORY_VMS => "vms",
            K_STORAGE_CATEGORY_GAMES => "games",
            _ => "other",
        }
    }

    #[must_use]
    pub fn category_for_ext_id(&self, ext_id: u16) -> u8 {
        if let Some(&cat) = self.ext_categories.get(usize::from(ext_id)) {
            return cat;
        }
        Self::classify_extension(self.extension_of(ext_id))
    }

    #[must_use]
    pub fn category_label_for(&self, cat: u8) -> &str {
        if let Some((_, label)) = self.category_labels.get(usize::from(cat)) {
            return label.as_str();
        }
        Self::category_label(cat)
    }

    #[must_use]
    pub fn category_id_for(&self, cat: u8) -> &str {
        if let Some((id, _)) = self.category_labels.get(usize::from(cat)) {
            return id.as_str();
        }
        Self::category_id(cat)
    }

    /// Current category of a file node of this tree.
    #[inline]
    #[must_use]
    pub fn file_category(&self, node: &StorageNode) -> u8 {
        if self.categories_by_extension && !node.is_dir() {
            self.ext_categories
                .get(usize::from(node.ext_id))
                .copied()
                .unwrap_or(K_STORAGE_CATEGORY_OTHER)
        } else {
            node.category_index
        }
    }

    /// Whether this tree already reflects `ruleset`.
    #[must_use]
    pub fn is_classified_by(&self, ruleset: &StorageCategoryRuleset) -> bool {
        self.category_ruleset_revision == ruleset.revision()
            || (ruleset.is_default() && self.category_ruleset_revision == 0)
    }

    /// Reclassifies extension summaries and category totals in-memory using `ruleset`
    /// without re-enumerating the filesystem (S6).
    pub fn reclassify_with_ruleset(
        &mut self,
        ruleset: &StorageCategoryRuleset,
        use_allocated_for_order: bool,
    ) {
        let classification = self.classify(ruleset, use_allocated_for_order);
        self.apply_classification(&classification);
    }

    /// Adopts `classification`, which must have been derived from this tree's payload.
    pub fn apply_classification(&mut self, classification: &StorageClassification) {
        self.category_ruleset_revision = classification.ruleset_revision;
        self.category_labels = classification.category_labels.clone();
        self.ext_categories = classification.ext_categories.clone();
        self.extension_breakdown = classification.extension_breakdown.clone();
        self.category_breakdown = classification.category_breakdown.clone();
        self.categories_by_extension = true;
    }

    /// Derives the classification of this tree under `ruleset` from its extension totals.
    #[must_use]
    pub fn classify(
        &self,
        ruleset: &StorageCategoryRuleset,
        use_allocated_for_order: bool,
    ) -> StorageClassification {
        let ext_categories = ruleset.map_tree_extensions(&self.extensions);
        let cat_count = ruleset.category_count().clamp(1, K_MAX_STORAGE_CATEGORIES);
        let mut extension_breakdown = (*self.extension_breakdown).clone();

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

        for ext in &mut extension_breakdown {
            let cat = ext_categories
                .get(usize::from(ext.ext_id))
                .copied()
                .unwrap_or(K_STORAGE_CATEGORY_OTHER);
            ext.category_index = cat;
            if ext.file_count == 0 {
                continue;
            }
            let ci = usize::from(cat);
            let cs = &mut cat_totals[ci];
            cs.logical_bytes = cs.logical_bytes.saturating_add(ext.logical_bytes);
            cs.allocated_bytes = cs.allocated_bytes.saturating_add(ext.allocated_bytes);
            cs.estimated_allocated_bytes = cs
                .estimated_allocated_bytes
                .saturating_add(ext.effective_allocated_bytes());
            cs.file_count = cs.file_count.saturating_add(ext.file_count);
            cs.shared_alias_count = cs.shared_alias_count.saturating_add(ext.shared_alias_count);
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

        for (cs, &(has_known, has_unknown)) in cat_totals.iter_mut().zip(cat_cov_flags.iter()) {
            if cs.file_count > 0 {
                cs.allocation_coverage = resolve_coverage(has_known, has_unknown);
            }
        }

        let mut category_breakdown: Vec<CategorySummary> = cat_totals
            .into_iter()
            .filter(|cs| cs.file_count > 0)
            .collect();
        category_breakdown.sort_by(|a, b| {
            let ma = if use_allocated_for_order {
                a.effective_allocated_bytes()
            } else {
                a.logical_bytes
            };
            let mb = if use_allocated_for_order {
                b.effective_allocated_bytes()
            } else {
                b.logical_bytes
            };
            mb.cmp(&ma)
                .then_with(|| b.logical_bytes.cmp(&a.logical_bytes))
                .then_with(|| b.file_count.cmp(&a.file_count))
                .then_with(|| a.category_index.cmp(&b.category_index))
        });
        StorageClassification {
            ruleset_revision: ruleset.revision(),
            category_labels: ruleset.category_labels_table().into(),
            ext_categories: ext_categories.into(),
            extension_breakdown: extension_breakdown.into(),
            category_breakdown: category_breakdown.into(),
        }
    }

    pub fn finalize_rollups(&mut self, use_allocated_for_order: bool) {
        self.finalize_rollups_at(use_allocated_for_order, current_utc_filetime());
    }

    pub fn finalize_rollups_at(&mut self, use_allocated_for_order: bool, now_ft: u64) {
        let _ = self.finalize_rollups_with_ruleset_cancellable(
            use_allocated_for_order,
            now_ft,
            None,
            || false,
        );
    }

    /// Runs full storage tree deduplication, bottom-up rollups, sibling sorting, and top-K
    /// aggregation while periodically polling `is_cancelled`.
    ///
    /// Returns `true` when rollups completed normally, or `false` if cancelled early.
    pub fn finalize_rollups_cancellable(
        &mut self,
        use_allocated_for_order: bool,
        now_ft: u64,
        is_cancelled: impl Fn() -> bool,
    ) -> bool {
        self.finalize_rollups_with_ruleset_cancellable(
            use_allocated_for_order,
            now_ft,
            None,
            is_cancelled,
        )
    }

    /// Variant of [`Self::finalize_rollups_cancellable`] that applies a committed
    /// [`StorageCategoryRuleset`] (when `Some`) during pass 3 without requiring a second walk.
    pub fn finalize_rollups_with_ruleset_cancellable(
        &mut self,
        use_allocated_for_order: bool,
        now_ft: u64,
        ruleset: Option<&StorageCategoryRuleset>,
        is_cancelled: impl Fn() -> bool,
    ) -> bool {
        self.extension_breakdown.clear();
        self.category_breakdown.clear();
        self.top_largest_files.clear();
        self.top_largest_folders.clear();
        self.recent_large_files.clear();

        if self.nodes.is_empty() {
            self.pending_file_identities.clear();
            self.pending_file_identities.shrink_to_fit();
            return !is_cancelled();
        }
        if is_cancelled() {
            self.pending_file_identities.clear();
            self.pending_file_identities.shrink_to_fit();
            return false;
        }
        let node_count = self.nodes.len();

        // Pass 0a: Normalize leaf file allocation fields so measured vs estimated bytes
        // are strictly separated before deduplication and bottom-up rollups.
        for (i, node) in self.nodes.iter_mut().enumerate() {
            if (i & 1023) == 0 && is_cancelled() {
                self.pending_file_identities.clear();
                self.pending_file_identities.shrink_to_fit();
                return false;
            }
            if node.is_dir() {
                continue;
            }
            node.flags &= !K_STORAGE_FLAG_ALLOCATED_PARTIAL;
            if node.is_hard_link_alias() {
                node.allocated_bytes = 0;
                node.estimated_allocated_bytes = 0;
            } else if node.is_allocated_known() {
                node.estimated_allocated_bytes = node.allocated_bytes;
            } else {
                node.allocated_bytes = 0;
                node.estimated_allocated_bytes = node.logical_bytes;
            }
            if node.is_identity_uncertain() {
                self.identity_uncertain = true;
            }
        }

        // Pass 0b: Deterministic volume-scoped hard-link deduplication BEFORE Pass 1 sums
        // and Pass 2 sibling reordering. Every alias remains navigable with its logical size;
        // measured physical allocation is charged once to the lexicographically smallest
        // case-folded relative path within scope so attribution is invariant to scan order.
        if !self.pending_file_identities.is_empty() {
            let pending = std::mem::take(&mut self.pending_file_identities);
            let pending_bytes =
                pending.capacity() * std::mem::size_of::<(u32, StorageFileIdentity)>();
            let mut volumes: Vec<u64> = Vec::with_capacity(2);
            let mut seen_64: HashMap<(u32, u64), u32, BuildHasherDefault<FastExtHasher>> =
                HashMap::with_capacity_and_hasher(
                    pending.len(),
                    BuildHasherDefault::<FastExtHasher>::default(),
                );
            let mut seen_128: HashMap<(u32, u64, u64), u32, BuildHasherDefault<FastExtHasher>> =
                HashMap::default();
            let mut shared_owners: HashSet<u32, BuildHasherDefault<FastExtHasher>> =
                HashSet::default();

            for (iter_idx, (node_idx, id)) in pending.into_iter().enumerate() {
                if (iter_idx & 1023) == 0 && is_cancelled() {
                    return false;
                }
                if (node_idx as usize) >= node_count
                    || self.nodes[node_idx as usize].is_dir()
                    || !id.is_valid()
                {
                    continue;
                }
                let vol_idx = match volumes.iter().position(|&v| v == id.volume_id) {
                    Some(i) => i as u32,
                    None => {
                        let i = volumes.len() as u32;
                        volumes.push(id.volume_id);
                        i
                    }
                };

                let existing_opt = if id.file_id_high == 0 {
                    seen_64.get(&(vol_idx, id.file_id_low)).copied()
                } else {
                    seen_128
                        .get(&(vol_idx, id.file_id_low, id.file_id_high))
                        .copied()
                };

                let Some(existing_idx) = existing_opt else {
                    if id.file_id_high == 0 {
                        seen_64.insert((vol_idx, id.file_id_low), node_idx);
                    } else {
                        seen_128.insert((vol_idx, id.file_id_low, id.file_id_high), node_idx);
                    }
                    continue;
                };

                if existing_idx == node_idx {
                    continue;
                }

                let candidate_wins =
                    compare_relative_paths_ci(self, node_idx, existing_idx) == Ordering::Less;
                let (winner_idx, loser_idx) = if candidate_wins {
                    if id.file_id_high == 0 {
                        seen_64.insert((vol_idx, id.file_id_low), node_idx);
                    } else {
                        seen_128.insert((vol_idx, id.file_id_low, id.file_id_high), node_idx);
                    }
                    shared_owners.remove(&existing_idx);
                    shared_owners.insert(node_idx);
                    (node_idx, existing_idx)
                } else {
                    shared_owners.insert(existing_idx);
                    (existing_idx, node_idx)
                };

                // Preserve measured allocation on the winner if only the loser had it known.
                let loser_known = self.nodes[loser_idx as usize].is_allocated_known();
                let loser_alloc = self.nodes[loser_idx as usize].allocated_bytes;
                let loser_est = self.nodes[loser_idx as usize].estimated_allocated_bytes;
                if !self.nodes[winner_idx as usize].is_allocated_known() && loser_known {
                    let w = &mut self.nodes[winner_idx as usize];
                    w.flags |= K_STORAGE_FLAG_ALLOCATED_KNOWN;
                    w.allocated_bytes = loser_alloc;
                    w.estimated_allocated_bytes = loser_alloc;
                }
                self.nodes[winner_idx as usize].flags &= !K_STORAGE_FLAG_HARD_LINK_ALIAS;

                let saved = if loser_known { loser_alloc } else { loser_est };
                self.shared_bytes_saved = self.shared_bytes_saved.saturating_add(saved);
                self.shared_alias_count = self.shared_alias_count.saturating_add(1);

                let loser = &mut self.nodes[loser_idx as usize];
                loser.flags |= K_STORAGE_FLAG_HARD_LINK_ALIAS;
                loser.allocated_bytes = 0;
                loser.estimated_allocated_bytes = 0;
            }

            self.shared_file_groups = self
                .shared_file_groups
                .saturating_add(shared_owners.len() as u32);
            let map_bytes = pending_bytes
                + seen_64.capacity() * (std::mem::size_of::<(u32, u64)>() + 8)
                + seen_128.capacity() * (std::mem::size_of::<(u32, u64, u64)>() + 8)
                + shared_owners.capacity() * 8;
            self.peak_identity_map_bytes = self.peak_identity_map_bytes.max(map_bytes);
        }

        // Pass 1: Build BFS traversal order of directories from root (0) and compute O(N) bottom-up sums,
        // propagating partial enumeration, uncertain identity, and exact/partial/unknown allocation coverage.
        let mut bfs_dirs = Vec::with_capacity((node_count / 8).max(16));
        if self.nodes[0].is_dir() {
            bfs_dirs.push(0u32);
        }
        let mut cursor = 0usize;
        while cursor < bfs_dirs.len() {
            if (cursor & 511) == 0 && is_cancelled() {
                return false;
            }
            let u = bfs_dirs[cursor] as usize;
            cursor += 1;
            let dir = self.nodes[u];
            if dir.child_count == 0 {
                continue;
            }
            let start = dir.first_child_idx as usize;
            let count = dir.child_count as usize;
            if start >= node_count || count > node_count - start {
                continue;
            }
            for c in start..start + count {
                if self.nodes[c].is_dir() && bfs_dirs.len() < node_count {
                    bfs_dirs.push(c as u32);
                }
            }
        }

        // Count directly partial directories before upward propagation inflates parent counts.
        let direct_partial_dirs = bfs_dirs
            .iter()
            .filter(|&&idx| self.nodes[idx as usize].is_partial())
            .count() as u32;
        self.partial_dir_count = self.partial_dir_count.max(direct_partial_dirs);
        if direct_partial_dirs > 0 {
            self.is_partial = true;
        }

        for (rev_idx, &u_idx) in bfs_dirs.iter().rev().enumerate() {
            if (rev_idx & 511) == 0 && is_cancelled() {
                return false;
            }
            let u = u_idx as usize;
            let dir = self.nodes[u];
            let mut sum_logical = 0u64;
            let mut sum_measured_allocated = 0u64;
            let mut sum_estimated_allocated = 0u64;
            let mut sum_files = 0u32;
            let mut sum_folders = 0u32;
            let mut has_known_file = false;
            let mut has_unknown_file = false;
            let mut any_partial = dir.is_partial();
            let mut any_uncertain_identity = dir.is_identity_uncertain();

            let start = dir.first_child_idx as usize;
            let count = dir.child_count as usize;
            if count > 0 && start < node_count && count <= node_count - start {
                for child in &self.nodes[start..start + count] {
                    sum_logical = sum_logical.saturating_add(child.logical_bytes);
                    sum_measured_allocated =
                        sum_measured_allocated.saturating_add(child.allocated_bytes);
                    sum_estimated_allocated =
                        sum_estimated_allocated.saturating_add(child.effective_allocated_bytes());
                    any_partial |= child.is_partial();
                    any_uncertain_identity |= child.is_identity_uncertain();

                    if child.is_dir() {
                        sum_folders = sum_folders
                            .saturating_add(1)
                            .saturating_add(child.folder_count);
                        sum_files = sum_files.saturating_add(child.file_count);
                        match child.allocation_coverage() {
                            AllocationCoverage::Exact => {
                                // An empty subfolder carries no file measurements and must not
                                // make a folder of unknown-allocation files look exact or partial.
                                if child.file_count > 0 {
                                    has_known_file = true;
                                }
                            }
                            AllocationCoverage::Partial => {
                                has_known_file = true;
                                has_unknown_file = true;
                            }
                            AllocationCoverage::Unknown => {
                                if child.file_count > 0 {
                                    has_unknown_file = true;
                                }
                            }
                        }
                    } else {
                        sum_files = sum_files.saturating_add(1);
                        if child.is_allocated_known() {
                            has_known_file = true;
                        } else {
                            has_unknown_file = true;
                        }
                    }
                }
            }

            let dir_mut = &mut self.nodes[u];
            dir_mut.logical_bytes = sum_logical;
            dir_mut.allocated_bytes = sum_measured_allocated;
            dir_mut.file_count = sum_files;
            dir_mut.folder_count = sum_folders;

            if any_partial {
                dir_mut.flags |= K_STORAGE_FLAG_PARTIAL;
                self.is_partial = true;
            }
            if any_uncertain_identity {
                dir_mut.flags |= K_STORAGE_FLAG_IDENTITY_UNCERTAIN;
                self.identity_uncertain = true;
            }

            if !has_unknown_file {
                dir_mut.flags |= K_STORAGE_FLAG_ALLOCATED_KNOWN;
                dir_mut.flags &= !K_STORAGE_FLAG_ALLOCATED_PARTIAL;
                dir_mut.estimated_allocated_bytes = sum_measured_allocated;
            } else if has_known_file {
                dir_mut.flags &= !K_STORAGE_FLAG_ALLOCATED_KNOWN;
                dir_mut.flags |= K_STORAGE_FLAG_ALLOCATED_PARTIAL;
                dir_mut.estimated_allocated_bytes = sum_estimated_allocated;
            } else {
                dir_mut.flags &=
                    !(K_STORAGE_FLAG_ALLOCATED_KNOWN | K_STORAGE_FLAG_ALLOCATED_PARTIAL);
                dir_mut.estimated_allocated_bytes = sum_estimated_allocated;
            }
        }

        // Pass 2: Top-down BFS sorting of every directory's contiguous child slice
        // descending by metric bytes, repairing immediate grandchildren's parent_idx.
        bfs_dirs.clear();
        if self.nodes[0].is_dir() {
            bfs_dirs.push(0u32);
        }
        let mut sort_cursor = 0usize;
        while sort_cursor < bfs_dirs.len() {
            if (sort_cursor & 255) == 0 && is_cancelled() {
                return false;
            }
            let u = bfs_dirs[sort_cursor] as usize;
            sort_cursor += 1;
            let dir = self.nodes[u];
            if !dir.is_dir() || dir.child_count == 0 {
                continue;
            }
            let start = dir.first_child_idx as usize;
            let count = dir.child_count as usize;
            if start >= node_count || count > node_count - start {
                continue;
            }

            if count > 1 {
                if !use_allocated_for_order {
                    self.nodes[start..start + count].sort_unstable_by(|a, b| {
                        b.logical_bytes
                            .cmp(&a.logical_bytes)
                            .then_with(|| b.is_dir().cmp(&a.is_dir()))
                            .then_with(|| a.name_offset.cmp(&b.name_offset))
                    });
                } else {
                    self.nodes[start..start + count].sort_unstable_by(|a, b| {
                        let ma = node_metric_bytes(a, true);
                        let mb = node_metric_bytes(b, true);
                        mb.cmp(&ma)
                            .then_with(|| b.logical_bytes.cmp(&a.logical_bytes))
                            .then_with(|| b.is_dir().cmp(&a.is_dir()))
                            .then_with(|| a.name_offset.cmp(&b.name_offset))
                    });
                }
            }

            if dir.folder_count > 0 {
                for c in start..start + count {
                    let child = self.nodes[c];
                    if !child.is_dir() || child.child_count == 0 {
                        continue;
                    }
                    if count > 1 {
                        let g_start = child.first_child_idx as usize;
                        let g_count = child.child_count as usize;
                        if g_start < node_count && g_count <= node_count - g_start {
                            for grandchild in &mut self.nodes[g_start..g_start + g_count] {
                                grandchild.parent_idx = c as u32;
                            }
                        }
                    }
                    bfs_dirs.push(c as u32);
                }
            }
        }

        // Pass 3: Extension breakdown, category breakdown, and top-K min-heaps,
        // keeping measured bytes and estimated totals distinct.
        let cat_count = if let Some(rs) = ruleset {
            self.category_ruleset_revision = rs.revision();
            self.category_labels = rs.category_labels_table().into();
            self.ext_categories = rs.map_tree_extensions(&self.extensions).into();
            rs.category_count().clamp(1, K_MAX_STORAGE_CATEGORIES)
        } else {
            self.ext_categories = self
                .extensions
                .iter()
                .enumerate()
                .map(|(i, ext)| {
                    if i == 0 || ext.is_empty() {
                        K_STORAGE_CATEGORY_OTHER
                    } else {
                        Self::classify_extension(ext)
                    }
                })
                .collect::<Vec<u8>>()
                .into();
            if self.category_labels.is_empty() {
                K_STORAGE_CATEGORY_COUNT
            } else {
                self.category_labels
                    .len()
                    .clamp(1, K_MAX_STORAGE_CATEGORIES)
            }
        };

        let mut ext_totals = vec![ExtensionSummary::default(); self.extensions.len()];
        let mut ext_cov_flags = vec![(false, false); self.extensions.len()]; // (has_known, has_unknown)
        for (i, es) in ext_totals.iter_mut().enumerate() {
            es.ext_id = i as u16;
        }

        let mut cat_totals: Vec<CategorySummary> = (0..cat_count)
            .map(|c| {
                let cat = c as u8;
                CategorySummary {
                    category_index: cat,
                    id: self.category_id_for(cat).to_owned(),
                    label: self.category_label_for(cat).to_owned(),
                    logical_bytes: 0,
                    allocated_bytes: 0,
                    estimated_allocated_bytes: 0,
                    allocation_coverage: AllocationCoverage::Unknown,
                    identity_uncertain: false,
                    file_count: 0,
                    shared_alias_count: 0,
                }
            })
            .collect();
        let mut cat_cov_flags = vec![(false, false); cat_count];

        const MAX_LARGEST_FILES: usize = 500;
        const MAX_LARGEST_FOLDERS: usize = 200;
        const MAX_RECENT_LARGE_FILES: usize = 200;
        const RECENT_LARGE_MIN_BYTES: u64 = 10 * 1024 * 1024;
        const THIRTY_DAYS_FILETIME: u64 = 30 * 24 * 60 * 60 * 10_000_000;
        let recent_cutoff_ft = now_ft.saturating_sub(THIRTY_DAYS_FILETIME);
        self.recent_cutoff_ft = recent_cutoff_ft;

        let mut largest_file_heap = BinaryHeap::with_capacity(MAX_LARGEST_FILES + 1);
        let mut largest_folder_heap = BinaryHeap::with_capacity(MAX_LARGEST_FOLDERS + 1);
        let mut recent_large_heap = BinaryHeap::with_capacity(MAX_RECENT_LARGE_FILES + 1);
        let mut min_file_primary = 0u64;
        let mut min_folder_primary = 0u64;
        let mut min_recent_primary = 0u64;

        let apply_ruleset_to_nodes = ruleset.is_some();
        self.categories_by_extension = apply_ruleset_to_nodes;

        for (idx, n) in self.nodes.iter_mut().enumerate() {
            if (idx & 1023) == 0 && is_cancelled() {
                return false;
            }
            let metric = node_metric_bytes(n, use_allocated_for_order);
            let measured_alloc = n.allocated_bytes;
            let est_alloc = n.effective_allocated_bytes();

            if n.is_dir() {
                if idx != 0
                    && (metric > 0 || n.logical_bytes > 0)
                    && (largest_folder_heap.len() < MAX_LARGEST_FOLDERS
                        || metric >= min_folder_primary)
                {
                    push_top_k(
                        &mut largest_folder_heap,
                        MAX_LARGEST_FOLDERS,
                        RankedNode {
                            primary_bytes: metric,
                            logical_bytes: n.logical_bytes,
                            node_idx: idx as u32,
                        },
                    );
                    if largest_folder_heap.len() == MAX_LARGEST_FOLDERS
                        && let Some(top) = largest_folder_heap.peek()
                    {
                        min_folder_primary = top.primary_bytes;
                    }
                }
                continue;
            }

            if apply_ruleset_to_nodes {
                n.category_index = self
                    .ext_categories
                    .get(usize::from(n.ext_id))
                    .copied()
                    .unwrap_or(K_STORAGE_CATEGORY_OTHER);
            }

            let cat = if usize::from(n.category_index) < cat_count {
                n.category_index
            } else {
                K_STORAGE_CATEGORY_OTHER
            };
            let cat_i = usize::from(cat);
            let cs = &mut cat_totals[cat_i];
            cs.logical_bytes = cs.logical_bytes.saturating_add(n.logical_bytes);
            cs.allocated_bytes = cs.allocated_bytes.saturating_add(measured_alloc);
            cs.estimated_allocated_bytes = cs.estimated_allocated_bytes.saturating_add(est_alloc);
            cs.file_count = cs.file_count.saturating_add(1);
            if n.is_hard_link_alias() {
                cs.shared_alias_count = cs.shared_alias_count.saturating_add(1);
            }
            if n.is_identity_uncertain() {
                cs.identity_uncertain = true;
            }
            if n.is_allocated_known() {
                cat_cov_flags[cat_i].0 = true;
            } else {
                cat_cov_flags[cat_i].1 = true;
            }

            let ext_idx = usize::from(n.ext_id);
            if ext_idx >= ext_totals.len() {
                let prev_len = ext_totals.len();
                ext_totals.resize(ext_idx + 1, ExtensionSummary::default());
                ext_cov_flags.resize(ext_idx + 1, (false, false));
                for (i, es) in ext_totals.iter_mut().enumerate().skip(prev_len) {
                    es.ext_id = i as u16;
                }
            }
            let es = &mut ext_totals[ext_idx];
            if es.file_count == 0 {
                es.category_index = cat;
            }
            es.logical_bytes = es.logical_bytes.saturating_add(n.logical_bytes);
            es.allocated_bytes = es.allocated_bytes.saturating_add(measured_alloc);
            es.estimated_allocated_bytes = es.estimated_allocated_bytes.saturating_add(est_alloc);
            es.file_count = es.file_count.saturating_add(1);
            if n.is_hard_link_alias() {
                es.shared_alias_count = es.shared_alias_count.saturating_add(1);
            }
            if n.is_identity_uncertain() {
                es.identity_uncertain = true;
            }
            if n.is_allocated_known() {
                ext_cov_flags[ext_idx].0 = true;
            } else {
                ext_cov_flags[ext_idx].1 = true;
            }

            if metric > 0 || n.logical_bytes > 0 {
                if largest_file_heap.len() < MAX_LARGEST_FILES || metric >= min_file_primary {
                    push_top_k(
                        &mut largest_file_heap,
                        MAX_LARGEST_FILES,
                        RankedNode {
                            primary_bytes: metric,
                            logical_bytes: n.logical_bytes,
                            node_idx: idx as u32,
                        },
                    );
                    if largest_file_heap.len() == MAX_LARGEST_FILES
                        && let Some(top) = largest_file_heap.peek()
                    {
                        min_file_primary = top.primary_bytes;
                    }
                }
                if metric >= RECENT_LARGE_MIN_BYTES
                    && n.modified_time >= recent_cutoff_ft
                    && (recent_large_heap.len() < MAX_RECENT_LARGE_FILES
                        || metric >= min_recent_primary)
                {
                    push_top_k(
                        &mut recent_large_heap,
                        MAX_RECENT_LARGE_FILES,
                        RankedNode {
                            primary_bytes: metric,
                            logical_bytes: n.logical_bytes,
                            node_idx: idx as u32,
                        },
                    );
                    if recent_large_heap.len() == MAX_RECENT_LARGE_FILES
                        && let Some(top) = recent_large_heap.peek()
                    {
                        min_recent_primary = top.primary_bytes;
                    }
                }
            }
        }

        for (es, &(has_known, has_unknown)) in ext_totals.iter_mut().zip(ext_cov_flags.iter()) {
            es.allocation_coverage = resolve_coverage(has_known, has_unknown);
        }
        for (cs, &(has_known, has_unknown)) in cat_totals.iter_mut().zip(cat_cov_flags.iter()) {
            cs.allocation_coverage = resolve_coverage(has_known, has_unknown);
        }

        self.extension_breakdown = ext_totals
            .into_iter()
            .filter(|es| es.file_count > 0)
            .collect::<Vec<_>>()
            .into();
        self.extension_breakdown.sort_by(|a, b| {
            let ma = if use_allocated_for_order {
                a.effective_allocated_bytes()
            } else {
                a.logical_bytes
            };
            let mb = if use_allocated_for_order {
                b.effective_allocated_bytes()
            } else {
                b.logical_bytes
            };
            mb.cmp(&ma)
                .then_with(|| b.logical_bytes.cmp(&a.logical_bytes))
                .then_with(|| b.file_count.cmp(&a.file_count))
        });

        self.category_breakdown = cat_totals
            .into_iter()
            .filter(|cs| cs.file_count > 0)
            .collect::<Vec<_>>()
            .into();
        self.category_breakdown.sort_by(|a, b| {
            let ma = if use_allocated_for_order {
                a.effective_allocated_bytes()
            } else {
                a.logical_bytes
            };
            let mb = if use_allocated_for_order {
                b.effective_allocated_bytes()
            } else {
                b.logical_bytes
            };
            mb.cmp(&ma)
                .then_with(|| b.logical_bytes.cmp(&a.logical_bytes))
                .then_with(|| b.file_count.cmp(&a.file_count))
        });

        self.top_largest_files = drain_top_k_descending(largest_file_heap).into();
        self.top_largest_folders = drain_top_k_descending(largest_folder_heap).into();
        self.recent_large_files = drain_top_k_descending(recent_large_heap).into();

        // Synchronize overall `coverage_status` without clobbering explicit `Cancelled`/`Failed`.
        if !matches!(
            self.coverage_status,
            ScanCoverageStatus::Cancelled | ScanCoverageStatus::Failed
        ) {
            self.coverage_status = if !self.scan_complete {
                ScanCoverageStatus::InProgress
            } else if self.is_partial {
                ScanCoverageStatus::Partial
            } else {
                ScanCoverageStatus::Complete
            };
        }
        !is_cancelled()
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

fn compare_u16_segment_ci(a: &[u16], b: &[u16]) -> Ordering {
    if a.iter().all(|&u| u <= 0x7F) && b.iter().all(|&u| u <= 0x7F) {
        let common = a.len().min(b.len());
        for i in 0..common {
            let ca = (a[i] as u8).to_ascii_lowercase();
            let cb = (b[i] as u8).to_ascii_lowercase();
            if ca != cb {
                return ca.cmp(&cb);
            }
        }
        return a.len().cmp(&b.len()).then_with(|| a.cmp(b));
    }
    let la = String::from_utf16_lossy(a).to_lowercase();
    let lb = String::from_utf16_lossy(b).to_lowercase();
    la.cmp(&lb).then_with(|| a.cmp(b))
}

fn compare_relative_paths_ci(tree: &StorageTree, a: u32, b: u32) -> Ordering {
    let chain_a = tree.ancestor_chain(a);
    let chain_b = tree.ancestor_chain(b);
    let mut ia = usize::from(chain_a.first() == Some(&0));
    let mut ib = usize::from(chain_b.first() == Some(&0));
    while ia < chain_a.len() && ib < chain_b.len() {
        let ord =
            compare_u16_segment_ci(tree.name_u16_of(chain_a[ia]), tree.name_u16_of(chain_b[ib]));
        if ord != Ordering::Equal {
            return ord;
        }
        ia += 1;
        ib += 1;
    }
    (chain_a.len() - ia)
        .cmp(&(chain_b.len() - ib))
        .then_with(|| a.cmp(&b))
}
