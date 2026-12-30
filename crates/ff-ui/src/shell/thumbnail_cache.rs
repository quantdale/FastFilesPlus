//! Asynchronous, bounded LRU cache of Windows Shell thumbnails via `IShellItemImageFactory`
//! (`ThumbnailCache.*`). Strictly cloud-placeholder safe (never triggers OneDrive hydration),
//! bounded across queued, active, pending native `HBITMAP`, and converted Direct2D resources (H1-H3).

use crate::app_messages::WM_APP_THUMBNAIL_READY;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ff_protocol::windows_path::is_same_or_descendant_windows_path;
use ff_ui_core::explorer_types::ExplorerFileItem;
use ff_ui_core::preview_model::{K_CLOUD_PLACEHOLDER_ATTRIBUTES, is_cloud_placeholder_attributes};
use ff_ui_core::seams::icon_lru::IconLru;
use ff_ui_win32::extended_path::extended_length_path_wide;
use ff_ui_win32::guards::{CoInitGuard, OwnedHandle, OwnedHbitmap};
use ff_ui_win32::util::to_wide_null;
use parking_lot::{Condvar, Mutex};

use crate::worker_lane::{K_IMAGE_WORKER_IDLE, WorkerPool};
use windows::Win32::Foundation::{HWND, LPARAM, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_BITMAP_PROPERTIES1, ID2D1Bitmap1, ID2D1DeviceContext,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{BITMAP, GetObjectW, HGDIOBJ, HPALETTE};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom, WICBitmapUsePremultipliedAlpha,
};
use windows::Win32::Storage::CloudFilters::{
    CF_PLACEHOLDER_STATE_IN_SYNC, CF_PLACEHOLDER_STATE_INVALID, CF_PLACEHOLDER_STATE_PARTIAL,
    CF_PLACEHOLDER_STATE_PARTIALLY_ON_DISK, CF_PLACEHOLDER_STATE_PLACEHOLDER,
    CfGetPlaceholderStateFromAttributeTag,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_ATTRIBUTE_UNPINNED,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_NO_RECALL, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FIND_FIRST_EX_FLAGS, FileAttributeTagInfo, FindClose, FindExInfoBasic, FindExSearchNameMatch,
    FindFirstFileExW, GET_FILEEX_INFO_LEVELS, GetFileAttributesExW, GetFileAttributesW,
    GetFileInformationByHandleEx, INVALID_FILE_ATTRIBUTES, OPEN_EXISTING,
    WIN32_FILE_ATTRIBUTE_DATA, WIN32_FIND_DATAW,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::UI::Shell::{
    IShellItem, IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK,
    SIIGBF_ICONONLY, SIIGBF_INCACHEONLY, SIIGBF_THUMBNAILONLY,
};
use windows::Win32::UI::WindowsAndMessaging::{IsWindow, PostMessageW};
use windows_core::{Interface, PCWSTR};

pub const K_MAX_CACHED_THUMBNAILS: usize = 256;
pub const K_MAX_PENDING_QUEUE: usize = 128;
pub const K_MAX_PENDING_HANDLES: usize = 48;
pub const K_MAX_PENDING_BITMAP_BYTES: usize = 16 * 1024 * 1024;
pub const K_MAX_FAILED_THUMBNAILS: usize = 512;
const K_MAX_LATEST_REVISION_TRACKED: usize = 4096;

/// File identity and content revision derived from already-known item metadata
/// without adding per-paint synchronous filesystem calls (H3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct ContentRevision {
    pub volume_row_id: i64,
    pub frn_low: u64,
    pub frn_high: u64,
    pub size_bytes: u64,
    pub modified_time: u64,
    pub created_time: u64,
    pub attributes: u32,
}

impl ContentRevision {
    #[must_use]
    pub const fn from_item(item: &ExplorerFileItem) -> Self {
        Self {
            volume_row_id: item.volume_row_id,
            frn_low: item.frn,
            frn_high: item.frn_high,
            size_bytes: item.size_bytes,
            modified_time: item.modified_time,
            created_time: item.created_time,
            attributes: item.attributes,
        }
    }

    /// Stable non-zero 64-bit fingerprint for correlating preview requests/deliveries.
    #[must_use]
    pub const fn fingerprint(self) -> u64 {
        const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
        const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
        let mut h = FNV_OFFSET;
        h = (h ^ (self.volume_row_id as u64)).wrapping_mul(FNV_PRIME);
        h = (h ^ self.frn_low).wrapping_mul(FNV_PRIME);
        h = (h ^ self.frn_high).wrapping_mul(FNV_PRIME);
        h = (h ^ self.size_bytes).wrapping_mul(FNV_PRIME);
        h = (h ^ self.modified_time).wrapping_mul(FNV_PRIME);
        h = (h ^ self.created_time).wrapping_mul(FNV_PRIME);
        h = (h ^ (self.attributes as u64)).wrapping_mul(FNV_PRIME);
        if h == 0 { 1 } else { h }
    }
}

/// Resource limits enforced across every stage of the thumbnail pipeline (H1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThumbnailCacheBudget {
    pub max_queued: usize,
    pub max_pending_handles: usize,
    pub max_pending_bytes: usize,
    pub max_converted_bitmaps: usize,
    pub max_failed_entries: usize,
}

impl Default for ThumbnailCacheBudget {
    fn default() -> Self {
        Self {
            max_queued: K_MAX_PENDING_QUEUE,
            max_pending_handles: K_MAX_PENDING_HANDLES,
            max_pending_bytes: K_MAX_PENDING_BITMAP_BYTES,
            max_converted_bitmaps: K_MAX_CACHED_THUMBNAILS,
            max_failed_entries: K_MAX_FAILED_THUMBNAILS,
        }
    }
}

/// Live and peak telemetry for verifying H1-H3 budgets, deduplication, and cleanup.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ThumbnailCacheMetrics {
    pub queued_count: usize,
    pub active_count: usize,
    pub pending_count: usize,
    pub pending_bytes: usize,
    pub converted_count: usize,
    pub failed_count: usize,
    pub peak_queued_count: usize,
    pub peak_pending_count: usize,
    pub peak_pending_bytes: usize,
    pub peak_converted_count: usize,
    pub resolutions_started: u64,
    pub resolutions_succeeded: u64,
    pub resolutions_failed: u64,
    pub duplicate_suppressed: u64,
    pub evicted_queued: u64,
    pub evicted_pending_handles: u64,
    pub evicted_pending_bytes: u64,
    /// Bitmaps larger than the whole byte budget, released instead of held.
    pub rejected_oversize: u64,
    pub ready_posts: u64,
    pub ready_coalesced: u64,
    pub ready_post_failures: u64,
    pub native_acquired: u64,
    pub native_released: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
}

/// Custom background thumbnail resolver callback (for deterministic testing).
pub type ThumbnailResolver =
    Arc<dyn Fn(&str, u32, ContentRevision, &AtomicBool) -> Option<OwnedHbitmap> + Send + Sync>;

/// Optional custom ready-signal notifier override (returns `true` on simulated post success).
pub type ThumbnailNotifyHook = Arc<dyn Fn(u64) -> bool + Send + Sync>;

/// Returns `true` if `attributes` / `reparse_tag` denote a dehydrated cloud placeholder.
/// Never treats `FILE_ATTRIBUTE_UNPINNED` alone as dehydrated without placeholder/partial state.
#[must_use]
pub fn is_dehydrated_cloud_placeholder(attributes: u32, reparse_tag: u32) -> bool {
    if attributes == INVALID_FILE_ATTRIBUTES {
        return false;
    }
    if (attributes & K_CLOUD_PLACEHOLDER_ATTRIBUTES) != 0 {
        return true;
    }
    if (attributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 && reparse_tag != 0 {
        // SAFETY: `CfGetPlaceholderStateFromAttributeTag` inspects integer attribute/tag values.
        let state = unsafe { CfGetPlaceholderStateFromAttributeTag(attributes, reparse_tag) };
        if state == CF_PLACEHOLDER_STATE_INVALID {
            return false;
        }
        if (state.0 & CF_PLACEHOLDER_STATE_PLACEHOLDER.0) == 0 {
            return false;
        }
        return (state.0
            & (CF_PLACEHOLDER_STATE_PARTIAL.0 | CF_PLACEHOLDER_STATE_PARTIALLY_ON_DISK.0))
            != 0
            || ((state.0 & CF_PLACEHOLDER_STATE_IN_SYNC.0) == 0
                && (attributes & FILE_ATTRIBUTE_UNPINNED.0) != 0);
    }
    false
}

/// Checks whether `path` is a dehydrated cloud placeholder without triggering hydration.
#[must_use]
pub fn is_dehydrated_cloud_placeholder_path(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let ext_wide = extended_length_path_wide(path);
    // SAFETY: Opens metadata-only handle with `FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OPEN_NO_RECALL`.
    let raw_handle = unsafe {
        CreateFileW(
            PCWSTR(ext_wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OPEN_NO_RECALL,
            None,
        )
    };
    if let Ok(raw) = raw_handle
        && let Some(handle) = OwnedHandle::from_raw(raw)
    {
        let mut tag_info = FILE_ATTRIBUTE_TAG_INFO::default();
        // SAFETY: `handle` is valid and `tag_info` matches `FileAttributeTagInfo`.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle.as_raw(),
                FileAttributeTagInfo,
                (&raw mut tag_info).cast(),
                std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
            )
            .is_ok()
        };
        if ok {
            return is_dehydrated_cloud_placeholder(tag_info.FileAttributes, tag_info.ReparseTag);
        }
    }

    let mut find_data = WIN32_FIND_DATAW::default();
    // SAFETY: `ext_wide` is NUL-terminated UTF-16.
    if let Ok(find_handle) = unsafe {
        FindFirstFileExW(
            PCWSTR(ext_wide.as_ptr()),
            FindExInfoBasic,
            (&raw mut find_data).cast(),
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_FLAGS(0),
        )
    } && !find_handle.is_invalid()
    {
        // SAFETY: `find_handle` was returned by `FindFirstFileExW`.
        unsafe {
            let _ = FindClose(find_handle);
        }
        let reparse_tag = if (find_data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            find_data.dwReserved0
        } else {
            0
        };
        return is_dehydrated_cloud_placeholder(find_data.dwFileAttributes, reparse_tag);
    }

    let mut attr_data = WIN32_FILE_ATTRIBUTE_DATA::default();
    // SAFETY: `ext_wide` is NUL-terminated UTF-16 and `attr_data` matches `GetFileExInfoStandard`.
    let got_attrs = unsafe {
        GetFileAttributesExW(
            PCWSTR(ext_wide.as_ptr()),
            GET_FILEEX_INFO_LEVELS(0),
            (&raw mut attr_data).cast(),
        )
        .is_ok()
    };
    if got_attrs {
        return is_dehydrated_cloud_placeholder(attr_data.dwFileAttributes, 0);
    }
    false
}

fn measure_hbitmap_bytes(hbitmap: &OwnedHbitmap, fallback_px: u32) -> usize {
    let mut bmp = BITMAP::default();
    // SAFETY: Querying GDI `BITMAP` header for an owned `HBITMAP`.
    let got = unsafe {
        GetObjectW(
            HGDIOBJ(hbitmap.as_raw().0),
            std::mem::size_of::<BITMAP>() as i32,
            Some((&raw mut bmp).cast()),
        )
    };
    if got > 0 && bmp.bmWidth != 0 && bmp.bmHeight != 0 {
        let w = bmp.bmWidth.unsigned_abs() as usize;
        let h = bmp.bmHeight.unsigned_abs() as usize;
        let bpp = usize::from(bmp.bmBitsPixel.max(32)).div_ceil(8);
        return w.saturating_mul(h).saturating_mul(bpp);
    }
    let px = fallback_px.max(1) as usize;
    px.saturating_mul(px).saturating_mul(4)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct ThumbnailKey {
    target_px: u32,
    path_lower: String,
    revision: ContentRevision,
}

impl ThumbnailKey {
    fn new(path: &str, target_px: u32, revision: ContentRevision) -> Self {
        Self {
            target_px,
            path_lower: path.to_lowercase(),
            revision,
        }
    }

    fn lru_string(&self) -> String {
        format!(
            "{}|{:x}|{}",
            self.target_px,
            self.revision.fingerprint(),
            self.path_lower
        )
    }
}

struct Request {
    key: ThumbnailKey,
    path: String,
    generation: u64,
    touched_seq: u64,
}

struct PendingBitmapEntry {
    bitmap: OwnedHbitmap,
    bytes: usize,
    last_touched_seq: u64,
}

struct MetricsCounters {
    peak_queued_count: AtomicUsize,
    peak_pending_count: AtomicUsize,
    peak_pending_bytes: AtomicUsize,
    peak_converted_count: AtomicUsize,
    resolutions_started: AtomicU64,
    resolutions_succeeded: AtomicU64,
    resolutions_failed: AtomicU64,
    duplicate_suppressed: AtomicU64,
    evicted_queued: AtomicU64,
    evicted_pending_handles: AtomicU64,
    evicted_pending_bytes: AtomicU64,
    rejected_oversize: AtomicU64,
    ready_posts: AtomicU64,
    ready_coalesced: AtomicU64,
    ready_post_failures: AtomicU64,
    native_acquired: AtomicU64,
    native_released: AtomicU64,
    cache_hits: AtomicU64,
    cache_misses: AtomicU64,
}

impl Default for MetricsCounters {
    fn default() -> Self {
        Self {
            peak_queued_count: AtomicUsize::new(0),
            peak_pending_count: AtomicUsize::new(0),
            peak_pending_bytes: AtomicUsize::new(0),
            peak_converted_count: AtomicUsize::new(0),
            resolutions_started: AtomicU64::new(0),
            resolutions_succeeded: AtomicU64::new(0),
            resolutions_failed: AtomicU64::new(0),
            duplicate_suppressed: AtomicU64::new(0),
            evicted_queued: AtomicU64::new(0),
            evicted_pending_handles: AtomicU64::new(0),
            evicted_pending_bytes: AtomicU64::new(0),
            rejected_oversize: AtomicU64::new(0),
            ready_posts: AtomicU64::new(0),
            ready_coalesced: AtomicU64::new(0),
            ready_post_failures: AtomicU64::new(0),
            native_acquired: AtomicU64::new(0),
            native_released: AtomicU64::new(0),
            cache_hits: AtomicU64::new(0),
            cache_misses: AtomicU64::new(0),
        }
    }
}

struct SharedState {
    stopping: AtomicBool,
    worker_alive: bool,
    generation: u64,
    access_seq: u64,
    wake_posted: bool,
    budget: ThumbnailCacheBudget,
    notify_hook: Option<ThumbnailNotifyHook>,

    in_flight_key: Option<ThumbnailKey>,
    in_flight_path: String,
    in_flight_touched_seq: u64,
    in_flight_cancel: Option<Arc<AtomicBool>>,

    queue: VecDeque<Request>,
    queued_set: HashSet<ThumbnailKey>,

    failed_set: HashSet<ThumbnailKey>,
    failed_order: VecDeque<ThumbnailKey>,

    latest_revisions: HashMap<(u32, String), ContentRevision>,
    latest_revision_order: VecDeque<(u32, String)>,

    pending_bitmaps: BTreeMap<ThumbnailKey, PendingBitmapEntry>,
    pending_bytes: usize,

    bitmaps: BTreeMap<ThumbnailKey, ID2D1Bitmap1>,
    lru_key_to_thumb: HashMap<String, ThumbnailKey>,
    lru: IconLru,
    /// Thumbnails drawn or wanted by the previous frame, and by the current one so far.
    shown_last_frame: usize,
    shown_this_frame: usize,
}

impl SharedState {
    /// Drops the least recently used bitmaps above the budget, but always keeps room for what
    /// one frame shows. With less, a large window full of small tiles would evict thumbnails it
    /// still shows and extract them again with every repaint.
    fn trim_converted(&mut self) {
        let limit = self
            .budget
            .max_converted_bitmaps
            .max(self.shown_last_frame)
            .max(self.shown_this_frame)
            .max(1);
        for victim_lru in self.lru.trim_to(limit) {
            if let Some(victim_key) = self.lru_key_to_thumb.remove(&victim_lru) {
                self.bitmaps.remove(&victim_key);
            }
        }
    }

    fn next_seq(&mut self) -> u64 {
        self.access_seq = self.access_seq.wrapping_add(1).max(1);
        self.access_seq
    }

    fn record_failed(&mut self, key: ThumbnailKey) {
        if self.failed_set.contains(&key) {
            return;
        }
        let max_failed = self.budget.max_failed_entries.max(1);
        while self.failed_order.len() >= max_failed {
            if let Some(old) = self.failed_order.pop_front() {
                self.failed_set.remove(&old);
            }
        }
        self.failed_set.insert(key.clone());
        self.failed_order.push_back(key);
    }

    fn purge_key(&mut self, key: &ThumbnailKey, dropped: &mut Vec<OwnedHbitmap>) {
        if let Some(entry) = self.pending_bitmaps.remove(key) {
            self.pending_bytes = self.pending_bytes.saturating_sub(entry.bytes);
            dropped.push(entry.bitmap);
        }
        if self.bitmaps.remove(key).is_some() {
            self.lru_key_to_thumb.remove(&key.lru_string());
        }
        self.failed_set.remove(key);
        if self.queued_set.remove(key) {
            self.queue.retain(|r| &r.key != key);
        }
        if self.in_flight_key.as_ref() == Some(key)
            && let Some(cancel) = self.in_flight_cancel.as_ref()
        {
            cancel.store(true, Ordering::Release);
        }
    }

    fn update_latest_revision(
        &mut self,
        target_px: u32,
        path_lower: &str,
        revision: ContentRevision,
        dropped: &mut Vec<OwnedHbitmap>,
    ) {
        let slot_key = (target_px, path_lower.to_owned());
        if let Some(&prev_rev) = self.latest_revisions.get(&slot_key) {
            if prev_rev != revision {
                let old_key = ThumbnailKey {
                    target_px,
                    path_lower: path_lower.to_owned(),
                    revision: prev_rev,
                };
                self.purge_key(&old_key, dropped);
                self.latest_revisions.insert(slot_key, revision);
            }
            return;
        }
        while self.latest_revisions.len() >= K_MAX_LATEST_REVISION_TRACKED {
            let Some(oldest) = self.latest_revision_order.pop_front() else {
                break;
            };
            self.latest_revisions.remove(&oldest);
        }
        self.latest_revisions.insert(slot_key.clone(), revision);
        self.latest_revision_order.push_back(slot_key);
    }

    fn evict_stale_pending_for(
        &mut self,
        incoming_bytes: usize,
        evicted: &mut Vec<OwnedHbitmap>,
        counters: &MetricsCounters,
    ) {
        let max_handles = self.budget.max_pending_handles.max(1);
        let max_bytes = self.budget.max_pending_bytes.max(1);

        while !self.pending_bitmaps.is_empty()
            && (self.pending_bitmaps.len() >= max_handles
                || self.pending_bytes.saturating_add(incoming_bytes) > max_bytes)
        {
            let victim_key = self
                .pending_bitmaps
                .iter()
                .min_by_key(|(_, entry)| entry.last_touched_seq)
                .map(|(k, _)| k.clone());
            let Some(victim_key) = victim_key else {
                break;
            };
            if let Some(victim) = self.pending_bitmaps.remove(&victim_key) {
                self.pending_bytes = self.pending_bytes.saturating_sub(victim.bytes);
                counters
                    .evicted_pending_handles
                    .fetch_add(1, Ordering::Relaxed);
                counters
                    .evicted_pending_bytes
                    .fetch_add(victim.bytes as u64, Ordering::Relaxed);
                evicted.push(victim.bitmap);
            }
        }
    }
}

// SAFETY: Synchronized via `Mutex`; `ID2D1Bitmap1` is COM-refcounted and only touched on UI thread.
unsafe impl Send for SharedState {}

type CacheState = Arc<(Mutex<SharedState>, Condvar, Condvar, MetricsCounters)>;

/// Marks the worker as gone however it ends, so the next request starts another.
struct WorkerExitGuard {
    state: CacheState,
    /// The worker said itself that it leaves, so another one may be running already.
    signed_off: bool,
}

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        if !self.signed_off {
            self.state.0.lock().worker_alive = false;
        }
    }
}

/// Asynchronous, bounded LRU cache of Windows Shell thumbnails via `IShellItemImageFactory`.
///
/// The extraction worker starts with the first request and is never joined: a shell
/// extension that ignores cancellation cannot hold up window destruction (H10).
pub struct ThumbnailCache {
    owner: isize,
    state: CacheState,
    pool: WorkerPool,
    resolver: Option<ThumbnailResolver>,
    wic_factory: Option<IWICImagingFactory>,
}

impl ThumbnailCache {
    #[must_use]
    pub fn new(owner: HWND) -> Self {
        Self::with_budget_and_resolver(owner, ThumbnailCacheBudget::default(), None)
    }

    /// Creates a `ThumbnailCache` with explicit resource budgets and an optional custom resolver.
    #[must_use]
    pub fn with_budget_and_resolver(
        owner: HWND,
        budget: ThumbnailCacheBudget,
        resolver: Option<ThumbnailResolver>,
    ) -> Self {
        Self::with_pool(owner, budget, resolver, WorkerPool::images())
    }

    /// As [`Self::with_budget_and_resolver`], admitting the worker through `pool`.
    #[must_use]
    pub fn with_pool(
        owner: HWND,
        budget: ThumbnailCacheBudget,
        resolver: Option<ThumbnailResolver>,
        pool: WorkerPool,
    ) -> Self {
        let state = Arc::new((
            Mutex::new(SharedState {
                stopping: AtomicBool::new(false),
                worker_alive: false,
                generation: 1,
                access_seq: 0,
                wake_posted: false,
                budget,
                notify_hook: None,
                in_flight_key: None,
                in_flight_path: String::new(),
                in_flight_touched_seq: 0,
                in_flight_cancel: None,
                queue: VecDeque::new(),
                queued_set: HashSet::new(),
                failed_set: HashSet::new(),
                failed_order: VecDeque::new(),
                latest_revisions: HashMap::new(),
                latest_revision_order: VecDeque::new(),
                pending_bitmaps: BTreeMap::new(),
                pending_bytes: 0,
                bitmaps: BTreeMap::new(),
                lru_key_to_thumb: HashMap::new(),
                lru: IconLru::new(),
                shown_last_frame: 0,
                shown_this_frame: 0,
            }),
            Condvar::new(),
            Condvar::new(),
            MetricsCounters::default(),
        ));

        Self {
            owner: owner.0 as isize,
            state,
            pool,
            resolver,
            wic_factory: None,
        }
    }

    /// Starts the worker if there is queued work and none is running. When the process is at
    /// its worker limit the queue stays as it is and the next request tries again.
    fn ensure_worker(&self, guard: &mut SharedState) {
        if guard.worker_alive || guard.queue.is_empty() {
            return;
        }
        let owner = self.owner;
        let state = Arc::clone(&self.state);
        let resolver = self.resolver.clone();
        guard.worker_alive = self.pool.start("ff-thumbnail-cache", move || {
            let mut exit = WorkerExitGuard {
                state: Arc::clone(&state),
                signed_off: false,
            };
            exit.signed_off = Self::worker_main(owner, state, resolver);
        });
    }

    /// Installs an optional ready-notification hook (for testing failed notification races).
    pub fn set_notify_hook(&self, hook: Option<ThumbnailNotifyHook>) {
        self.state.0.lock().notify_hook = hook;
    }

    /// Queues background thumbnail fetch using legacy `(path, target_px, attributes)` identity.
    pub fn prefetch(&self, path: &str, target_px: u32, attributes: u32) {
        self.prefetch_with_revision(
            path,
            target_px,
            ContentRevision {
                attributes,
                ..Default::default()
            },
        );
    }

    /// Queues background thumbnail fetch keyed by `(target_px, path, ContentRevision)` (H1-H3).
    ///
    /// - Skips dehydrated cloud placeholders without triggering recall.
    /// - Purges stale positive, pending, queued, in-flight, and failed entries on revision change.
    /// - Deduplicates queued, active (in-flight), pending, and converted keys.
    pub fn prefetch_with_revision(&self, path: &str, target_px: u32, revision: ContentRevision) {
        if path.is_empty() || target_px == 0 {
            return;
        }
        // Cloud placeholder safety: never enqueue dehydrated placeholders for extraction.
        if is_cloud_placeholder_attributes(revision.attributes) {
            return;
        }
        let key = ThumbnailKey::new(path, target_px, revision);
        let mut dropped_bitmaps = Vec::new();

        // Scope lock and early returns inside a closure so any bitmaps purged by
        // `update_latest_revision` are always dropped outside the mutex and accounted for.
        (|| {
            let (lock, work_cv, _, counters) = &*self.state;
            let mut guard = lock.lock();
            if guard.stopping.load(Ordering::Acquire) {
                return;
            }
            guard.update_latest_revision(
                target_px,
                &key.path_lower,
                revision,
                &mut dropped_bitmaps,
            );

            self.ensure_worker(&mut guard);
            let seq = guard.next_seq();
            if guard.bitmaps.contains_key(&key) {
                guard.lru.touch(&key.lru_string());
                return;
            }
            if let Some(pending) = guard.pending_bitmaps.get_mut(&key) {
                pending.last_touched_seq = seq;
                return;
            }
            // Single-owner deduplication (H2): never re-enqueue a key currently resolving in-flight.
            if guard.in_flight_key.as_ref() == Some(&key) {
                guard.in_flight_touched_seq = seq;
                counters
                    .duplicate_suppressed
                    .fetch_add(1, Ordering::Relaxed);
                return;
            }
            if guard.queued_set.contains(&key) {
                // Promote visible/re-requested key to the hot LIFO back of the queue.
                if let Some(pos) = guard.queue.iter().position(|r| r.key == key)
                    && let Some(mut req) = guard.queue.remove(pos)
                {
                    req.touched_seq = seq;
                    guard.queue.push_back(req);
                }
                counters
                    .duplicate_suppressed
                    .fetch_add(1, Ordering::Relaxed);
                return;
            }
            if guard.failed_set.contains(&key) {
                return;
            }

            let max_q = guard.budget.max_queued.max(1);
            while guard.queue.len() >= max_q {
                if let Some(old) = guard.queue.pop_front() {
                    guard.queued_set.remove(&old.key);
                    counters.evicted_queued.fetch_add(1, Ordering::Relaxed);
                }
            }
            let generation = guard.generation;
            guard.queued_set.insert(key.clone());
            guard.queue.push_back(Request {
                key,
                path: path.to_owned(),
                generation,
                touched_seq: seq,
            });
            counters
                .peak_queued_count
                .fetch_max(guard.queue.len(), Ordering::Relaxed);
            self.ensure_worker(&mut guard);
            work_cv.notify_one();
        })();

        if !dropped_bitmaps.is_empty() {
            let released = dropped_bitmaps.len() as u64;
            drop(dropped_bitmaps);
            self.state
                .3
                .native_released
                .fetch_add(released, Ordering::Relaxed);
        }
    }

    /// Acknowledges a coalesced `WM_APP_THUMBNAIL_READY` wake before repainting (H2).
    /// Returns `true` if pending thumbnails are waiting for UI conversion.
    #[must_use]
    pub fn acknowledge_ready_signal(&self) -> bool {
        let mut guard = self.state.0.lock();
        guard.wake_posted = false;
        !guard.pending_bitmaps.is_empty()
    }

    /// Call before a frame is drawn. The cache then never holds fewer thumbnails than that
    /// frame or the one before shows, and gives the extra ones back once fewer are shown.
    pub fn begin_frame(&self) {
        let mut guard = self.state.0.lock();
        guard.shown_last_frame = std::mem::take(&mut guard.shown_this_frame);
        guard.trim_converted();
    }

    /// Returns cached `ID2D1Bitmap1` or converts a pending `HBITMAP` on the UI thread.
    pub fn get(
        &mut self,
        ctx: &ID2D1DeviceContext,
        path: &str,
        target_px: u32,
    ) -> Option<ID2D1Bitmap1> {
        let rev = {
            let guard = self.state.0.lock();
            guard
                .latest_revisions
                .get(&(target_px, path.to_lowercase()))
                .copied()
                .unwrap_or_default()
        };
        self.get_with_revision(ctx, path, target_px, rev)
    }

    /// Returns cached `ID2D1Bitmap1` or converts a pending `HBITMAP` matching `revision` (H3).
    pub fn get_with_revision(
        &mut self,
        ctx: &ID2D1DeviceContext,
        path: &str,
        target_px: u32,
        revision: ContentRevision,
    ) -> Option<ID2D1Bitmap1> {
        if path.is_empty() || target_px == 0 {
            return None;
        }
        let key = ThumbnailKey::new(path, target_px, revision);
        let expected_gen;
        let pending_entry = {
            let mut guard = self.state.0.lock();
            expected_gen = guard.generation;
            guard.shown_this_frame += 1;
            if let Some(bmp) = guard.bitmaps.get(&key).cloned() {
                guard.lru.touch(&key.lru_string());
                self.state.3.cache_hits.fetch_add(1, Ordering::Relaxed);
                return Some(bmp);
            }
            if let Some(entry) = guard.pending_bitmaps.remove(&key) {
                guard.pending_bytes = guard.pending_bytes.saturating_sub(entry.bytes);
                if guard.pending_bitmaps.is_empty() {
                    guard.wake_posted = false;
                }
                Some(entry)
            } else {
                self.state.3.cache_misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }?;

        self.convert_pending_bitmap(ctx, key, expected_gen, pending_entry.bitmap)
    }

    /// Consumes a pending native `HBITMAP` without D2D upload (for headless scroll/turnover tests).
    #[must_use]
    pub fn take_pending_handle_for_test(
        &self,
        path: &str,
        target_px: u32,
        revision: ContentRevision,
    ) -> bool {
        let key = ThumbnailKey::new(path, target_px, revision);
        let removed = {
            let mut guard = self.state.0.lock();
            if let Some(entry) = guard.pending_bitmaps.remove(&key) {
                guard.pending_bytes = guard.pending_bytes.saturating_sub(entry.bytes);
                if guard.pending_bitmaps.is_empty() {
                    guard.wake_posted = false;
                }
                Some(entry.bitmap)
            } else {
                None
            }
        };
        if let Some(bmp) = removed {
            drop(bmp);
            self.state.3.native_released.fetch_add(1, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    /// Snapshot of current and peak counts, bytes, deduplication, and handle balance.
    #[must_use]
    pub fn metrics(&self) -> ThumbnailCacheMetrics {
        let (lock, _, _, counters) = &*self.state;
        let guard = lock.lock();
        ThumbnailCacheMetrics {
            queued_count: guard.queue.len(),
            active_count: usize::from(guard.in_flight_key.is_some()),
            pending_count: guard.pending_bitmaps.len(),
            pending_bytes: guard.pending_bytes,
            converted_count: guard.bitmaps.len(),
            failed_count: guard.failed_set.len(),
            peak_queued_count: counters.peak_queued_count.load(Ordering::Relaxed),
            peak_pending_count: counters.peak_pending_count.load(Ordering::Relaxed),
            peak_pending_bytes: counters.peak_pending_bytes.load(Ordering::Relaxed),
            peak_converted_count: counters.peak_converted_count.load(Ordering::Relaxed),
            resolutions_started: counters.resolutions_started.load(Ordering::Relaxed),
            resolutions_succeeded: counters.resolutions_succeeded.load(Ordering::Relaxed),
            resolutions_failed: counters.resolutions_failed.load(Ordering::Relaxed),
            duplicate_suppressed: counters.duplicate_suppressed.load(Ordering::Relaxed),
            evicted_queued: counters.evicted_queued.load(Ordering::Relaxed),
            evicted_pending_handles: counters.evicted_pending_handles.load(Ordering::Relaxed),
            evicted_pending_bytes: counters.evicted_pending_bytes.load(Ordering::Relaxed),
            rejected_oversize: counters.rejected_oversize.load(Ordering::Relaxed),
            ready_posts: counters.ready_posts.load(Ordering::Relaxed),
            ready_coalesced: counters.ready_coalesced.load(Ordering::Relaxed),
            ready_post_failures: counters.ready_post_failures.load(Ordering::Relaxed),
            native_acquired: counters.native_acquired.load(Ordering::Relaxed),
            native_released: counters.native_released.load(Ordering::Relaxed),
            cache_hits: counters.cache_hits.load(Ordering::Relaxed),
            cache_misses: counters.cache_misses.load(Ordering::Relaxed),
        }
    }

    /// Drops device-dependent D2D bitmaps, retires pending native handles, and invalidates
    /// in-flight/queued work from the prior generation (called on device loss, DPI change, or teardown).
    pub fn flush(&self) {
        let drained: Vec<OwnedHbitmap> = {
            let mut guard = self.state.0.lock();
            guard.generation = guard.generation.wrapping_add(1).max(1);
            guard.wake_posted = false;
            guard.bitmaps.clear();
            guard.lru_key_to_thumb.clear();
            guard.lru.clear();
            guard.failed_set.clear();
            guard.failed_order.clear();
            guard.queue.clear();
            guard.queued_set.clear();
            guard.latest_revisions.clear();
            guard.latest_revision_order.clear();
            if let Some(cancel) = guard.in_flight_cancel.as_ref() {
                cancel.store(true, Ordering::Release);
            }
            guard.pending_bytes = 0;
            std::mem::take(&mut guard.pending_bitmaps)
                .into_values()
                .map(|e| e.bitmap)
                .collect()
        };
        if !drained.is_empty() {
            let count = drained.len() as u64;
            drop(drained);
            self.state
                .3
                .native_released
                .fetch_add(count, Ordering::Relaxed);
        }
    }

    /// Releases queued, cached, pending, failed, and in-flight thumbnail state matching
    /// `target_paths` (or descendants) before or after a file mutation (H3).
    pub fn release_matching_paths(&self, target_paths: &[String], timeout_ms: u32) {
        if target_paths.is_empty() {
            return;
        }
        let matches_any = |candidate: &str| -> bool {
            !candidate.is_empty()
                && target_paths
                    .iter()
                    .any(|target| is_same_or_descendant_windows_path(candidate, target))
        };

        let mut drained = Vec::new();
        {
            let (lock, _, idle_cv, _) = &*self.state;
            let mut guard = lock.lock();

            let mut idx = 0;
            while idx < guard.queue.len() {
                if matches_any(&guard.queue[idx].path) {
                    if let Some(removed) = guard.queue.remove(idx) {
                        guard.queued_set.remove(&removed.key);
                    }
                } else {
                    idx += 1;
                }
            }

            guard.failed_set.retain(|k| !matches_any(&k.path_lower));
            guard.failed_order.retain(|k| !matches_any(&k.path_lower));
            guard.latest_revisions.retain(|(_, p), _| !matches_any(p));
            guard.latest_revision_order.retain(|(_, p)| !matches_any(p));

            let pending_victims: Vec<ThumbnailKey> = guard
                .pending_bitmaps
                .keys()
                .filter(|k| matches_any(&k.path_lower))
                .cloned()
                .collect();
            for k in pending_victims {
                if let Some(entry) = guard.pending_bitmaps.remove(&k) {
                    guard.pending_bytes = guard.pending_bytes.saturating_sub(entry.bytes);
                    drained.push(entry.bitmap);
                }
            }

            let bitmap_victims: Vec<ThumbnailKey> = guard
                .bitmaps
                .keys()
                .filter(|k| matches_any(&k.path_lower))
                .cloned()
                .collect();
            for k in bitmap_victims {
                guard.bitmaps.remove(&k);
                guard.lru_key_to_thumb.remove(&k.lru_string());
            }

            if !guard.in_flight_path.is_empty() && matches_any(&guard.in_flight_path) {
                if let Some(cancel) = guard.in_flight_cancel.as_ref() {
                    cancel.store(true, Ordering::Release);
                }
                let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
                while !guard.stopping.load(Ordering::Acquire)
                    && !guard.in_flight_path.is_empty()
                    && matches_any(&guard.in_flight_path)
                {
                    if idle_cv.wait_until(&mut guard, deadline).timed_out() {
                        break;
                    }
                }
            }
        }

        if !drained.is_empty() {
            let count = drained.len() as u64;
            drop(drained);
            self.state
                .3
                .native_released
                .fetch_add(count, Ordering::Relaxed);
        }
    }

    fn ensure_wic_factory(&mut self) -> Option<&IWICImagingFactory> {
        if self.wic_factory.is_none() {
            // SAFETY: Creating in-proc `CLSID_WICImagingFactory` on the UI STA thread.
            self.wic_factory = unsafe {
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()
            };
        }
        self.wic_factory.as_ref()
    }

    fn convert_pending_bitmap(
        &mut self,
        ctx: &ID2D1DeviceContext,
        key: ThumbnailKey,
        expected_gen: u64,
        hbitmap: OwnedHbitmap,
    ) -> Option<ID2D1Bitmap1> {
        let converted = (|| -> Option<ID2D1Bitmap1> {
            let wic = self.ensure_wic_factory()?.clone();
            // SAFETY: Converting `hbitmap` to 32bppPBGRA WIC bitmap and creating a D2D bitmap.
            unsafe {
                let wic_bmp = wic
                    .CreateBitmapFromHBITMAP(
                        hbitmap.as_raw(),
                        HPALETTE::default(),
                        WICBitmapUsePremultipliedAlpha,
                    )
                    .ok()?;
                let converter = wic.CreateFormatConverter().ok()?;
                converter
                    .Initialize(
                        &wic_bmp,
                        &GUID_WICPixelFormat32bppPBGRA,
                        WICBitmapDitherTypeNone,
                        None,
                        0.0,
                        WICBitmapPaletteTypeCustom,
                    )
                    .ok()?;

                let props = D2D1_BITMAP_PROPERTIES1 {
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                    },
                    dpiX: 96.0,
                    dpiY: 96.0,
                    bitmapOptions: Default::default(),
                    colorContext: std::mem::ManuallyDrop::new(None),
                };
                ctx.CreateBitmapFromWicBitmap(&converter, Some(&props)).ok()
            }
        })();

        // Always release the native HBITMAP exactly once whether conversion succeeded or failed.
        drop(hbitmap);
        self.state.3.native_released.fetch_add(1, Ordering::Relaxed);

        let d2d_bitmap = converted?;

        let mut guard = self.state.0.lock();
        if guard.stopping.load(Ordering::Acquire) || guard.generation != expected_gen {
            return None;
        }
        if guard
            .latest_revisions
            .get(&(key.target_px, key.path_lower.clone()))
            .is_some_and(|&latest| latest != key.revision)
        {
            return None;
        }
        let lru_str = key.lru_string();
        guard.bitmaps.insert(key.clone(), d2d_bitmap.clone());
        guard.lru_key_to_thumb.insert(lru_str.clone(), key);
        guard.lru.touch(&lru_str);
        guard.trim_converted();
        self.state
            .3
            .peak_converted_count
            .fetch_max(guard.bitmaps.len(), Ordering::Relaxed);
        Some(d2d_bitmap)
    }

    /// Returns whether the worker left because nothing was asked of it for a while.
    fn worker_main(
        owner_raw: isize,
        state: CacheState,
        resolver: Option<ThumbnailResolver>,
    ) -> bool {
        let _co = CoInitGuard::sta();
        let (lock, work_cv, idle_cv, counters) = &*state;

        loop {
            let (req, cancel_flag, max_bytes) = {
                let mut guard = lock.lock();
                while !guard.stopping.load(Ordering::Acquire) && guard.queue.is_empty() {
                    let idle = work_cv
                        .wait_for(&mut guard, K_IMAGE_WORKER_IDLE)
                        .timed_out();
                    if idle && guard.queue.is_empty() {
                        guard.worker_alive = false;
                        return true;
                    }
                }
                if guard.stopping.load(Ordering::Acquire) {
                    return false;
                }
                // LIFO-biased: newest visible items resolve first when scrolling quickly.
                let Some(r) = guard.queue.pop_back() else {
                    continue;
                };
                guard.queued_set.remove(&r.key);
                if r.generation != guard.generation {
                    continue;
                }
                let cancel = Arc::new(AtomicBool::new(false));
                guard.in_flight_key = Some(r.key.clone());
                guard.in_flight_path = r.path.clone();
                guard.in_flight_touched_seq = r.touched_seq;
                guard.in_flight_cancel = Some(Arc::clone(&cancel));
                (r, cancel, guard.budget.max_pending_bytes.max(1))
            };

            counters.resolutions_started.fetch_add(1, Ordering::Relaxed);
            // A resolver that unwinds counts as a failed extraction of this key.
            let bmp = catch_unwind(AssertUnwindSafe(|| match resolver.as_ref() {
                Some(custom) => {
                    if is_cloud_placeholder_attributes(req.key.revision.attributes) {
                        None
                    } else {
                        custom(&req.path, req.key.target_px, req.key.revision, &cancel_flag)
                    }
                }
                None => Self::resolve_thumbnail(
                    &req.path,
                    req.key.target_px,
                    req.key.revision.attributes,
                    max_bytes,
                ),
            }))
            .unwrap_or_default();
            if bmp.is_some() {
                counters.native_acquired.fetch_add(1, Ordering::Relaxed);
                counters
                    .resolutions_succeeded
                    .fetch_add(1, Ordering::Relaxed);
            } else {
                counters.resolutions_failed.fetch_add(1, Ordering::Relaxed);
            }
            let bmp_bytes = bmp
                .as_ref()
                .map_or(0, |b| measure_hbitmap_bytes(b, req.key.target_px));

            let mut evicted: Vec<OwnedHbitmap> = Vec::new();
            let mut posted = None;
            let mut hook_call: Option<(ThumbnailNotifyHook, u64)> = None;

            {
                let mut guard = lock.lock();
                let effective_seq = guard.in_flight_touched_seq.max(req.touched_seq);
                guard.in_flight_key = None;
                guard.in_flight_path.clear();
                guard.in_flight_touched_seq = 0;
                guard.in_flight_cancel = None;
                idle_cv.notify_all();

                let retired = guard.stopping.load(Ordering::Acquire)
                    || cancel_flag.load(Ordering::Acquire)
                    || req.generation != guard.generation
                    || guard
                        .latest_revisions
                        .get(&(req.key.target_px, req.key.path_lower.clone()))
                        .is_some_and(|&latest| latest != req.key.revision);

                if retired {
                    if let Some(b) = bmp {
                        evicted.push(b);
                    }
                } else if let Some(hbmp) = bmp {
                    if guard.pending_bitmaps.contains_key(&req.key)
                        || guard.bitmaps.contains_key(&req.key)
                    {
                        evicted.push(hbmp);
                    } else if bmp_bytes > max_bytes {
                        // It could only be held by evicting everything else and still
                        // overrunning the budget. Remember the key so repaints do not extract
                        // it again; changed content or another size has another key (H11).
                        counters.rejected_oversize.fetch_add(1, Ordering::Relaxed);
                        evicted.push(hbmp);
                        guard.record_failed(req.key);
                    } else {
                        guard.evict_stale_pending_for(bmp_bytes, &mut evicted, counters);
                        guard.pending_bytes = guard.pending_bytes.saturating_add(bmp_bytes);
                        guard.pending_bitmaps.insert(
                            req.key,
                            PendingBitmapEntry {
                                bitmap: hbmp,
                                bytes: bmp_bytes,
                                last_touched_seq: effective_seq,
                            },
                        );
                        counters
                            .peak_pending_count
                            .fetch_max(guard.pending_bitmaps.len(), Ordering::Relaxed);
                        counters
                            .peak_pending_bytes
                            .fetch_max(guard.pending_bytes, Ordering::Relaxed);

                        if owner_raw != 0 || guard.notify_hook.is_some() {
                            if !guard.wake_posted {
                                guard.wake_posted = true;
                                if let Some(hook) = guard.notify_hook.clone() {
                                    hook_call = Some((hook, guard.generation));
                                } else {
                                    // Posted under the lock, so it cannot follow the owner's
                                    // teardown to a window that reuses the HWND value.
                                    let hwnd = HWND(owner_raw as *mut core::ffi::c_void);
                                    // SAFETY: Wake-only notification (`LPARAM(0)`) for
                                    // coalesced repaint.
                                    posted = Some(unsafe {
                                        PostMessageW(
                                            Some(hwnd),
                                            WM_APP_THUMBNAIL_READY,
                                            WPARAM(guard.generation as usize),
                                            LPARAM(0),
                                        )
                                        .is_ok()
                                    });
                                }
                            } else {
                                counters.ready_coalesced.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                } else {
                    guard.record_failed(req.key);
                }
            }

            // Release retired/evicted native HBITMAPs outside the mutex on the worker thread.
            if !evicted.is_empty() {
                let count = evicted.len() as u64;
                drop(evicted);
                counters.native_released.fetch_add(count, Ordering::Relaxed);
            }

            if let Some((hook, generation)) = hook_call {
                posted = Some(hook(generation));
            }
            if let Some(posted) = posted {
                if posted {
                    counters.ready_posts.fetch_add(1, Ordering::Relaxed);
                } else {
                    counters.ready_post_failures.fetch_add(1, Ordering::Relaxed);
                    // On failed notification to a dead/missing window, drop pending handles once.
                    let owner_dead = owner_raw == 0 || {
                        let hwnd = HWND(owner_raw as *mut core::ffi::c_void);
                        // SAFETY: Querying Win32 validity of owner HWND after failed PostMessageW.
                        !unsafe { IsWindow(Some(hwnd)).as_bool() }
                    };
                    let drained: Vec<OwnedHbitmap> = {
                        let mut guard = lock.lock();
                        guard.wake_posted = false;
                        if owner_dead || guard.stopping.load(Ordering::Acquire) {
                            guard.pending_bytes = 0;
                            std::mem::take(&mut guard.pending_bitmaps)
                                .into_values()
                                .map(|e| e.bitmap)
                                .collect()
                        } else {
                            Vec::new()
                        }
                    };
                    if !drained.is_empty() {
                        let count = drained.len() as u64;
                        drop(drained);
                        counters.native_released.fetch_add(count, Ordering::Relaxed);
                    }
                }
            }
        }
    }

    fn resolve_thumbnail(
        path: &str,
        target_px: u32,
        attributes: u32,
        max_bytes: usize,
    ) -> Option<OwnedHbitmap> {
        if path.is_empty() || target_px == 0 {
            return None;
        }
        let ext_wide = extended_length_path_wide(path);
        let effective_attrs = if attributes == 0 {
            // SAFETY: `ext_wide` is NUL-terminated UTF-16.
            let disk_attrs = unsafe { GetFileAttributesW(PCWSTR(ext_wide.as_ptr())) };
            if disk_attrs == INVALID_FILE_ATTRIBUTES {
                return None;
            }
            disk_attrs
        } else {
            attributes
        };

        const CLOUD_OR_REPARSE_MASK: u32 = FILE_ATTRIBUTE_REPARSE_POINT.0
            | FILE_ATTRIBUTE_UNPINNED.0
            | K_CLOUD_PLACEHOLDER_ATTRIBUTES;
        let has_cloud_or_reparse_bits = effective_attrs != INVALID_FILE_ATTRIBUTES
            && (effective_attrs & CLOUD_OR_REPARSE_MASK) != 0;

        let dehydrated = if is_cloud_placeholder_attributes(effective_attrs) {
            true
        } else if has_cloud_or_reparse_bits {
            is_dehydrated_cloud_placeholder_path(path)
        } else {
            false
        };
        // Never risk shell hydration on dehydrated cloud placeholders (H3/cloud policy).
        if dehydrated {
            return None;
        }
        let cache_only = has_cloud_or_reparse_bits;

        let path_wide = to_wide_null(path);
        // SAFETY: Resolving `IShellItem` from parsing name (`path` then `ext_wide`).
        let item: IShellItem = unsafe {
            SHCreateItemFromParsingName(PCWSTR(path_wide.as_ptr()), None)
                .or_else(|_| SHCreateItemFromParsingName(PCWSTR(ext_wide.as_ptr()), None))
                .ok()?
        };
        let factory: IShellItemImageFactory = item.cast().ok()?;
        let size = SIZE {
            cx: target_px as i32,
            cy: target_px as i32,
        };
        let thumb_flags = if cache_only {
            SIIGBF_THUMBNAILONLY | SIIGBF_BIGGERSIZEOK | SIIGBF_INCACHEONLY
        } else {
            SIIGBF_THUMBNAILONLY | SIIGBF_BIGGERSIZEOK
        };
        let icon_flags = if cache_only {
            SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK | SIIGBF_INCACHEONLY
        } else {
            SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK
        };

        // SAFETY: Fetching cached/extracted thumbnail without hydrating online-only files.
        let image = unsafe {
            factory
                .GetImage(size, thumb_flags)
                .or_else(|_| factory.GetImage(size, icon_flags))
                .ok()
                .and_then(OwnedHbitmap::from_raw)?
        };
        if measure_hbitmap_bytes(&image, target_px) <= max_bytes {
            return Some(image);
        }
        // The handler returned far more than was asked for. Without BIGGERSIZEOK the shell
        // scales to the requested size.
        drop(image);
        // SAFETY: As above.
        unsafe {
            factory
                .GetImage(size, thumb_flags & !SIIGBF_BIGGERSIZEOK)
                .ok()
                .and_then(OwnedHbitmap::from_raw)
        }
    }
}

impl Drop for ThumbnailCache {
    fn drop(&mut self) {
        // Release converted bitmaps here, on the UI thread that owns the device context: the
        // worker may hold the last reference to the shared state.
        let (pending, converted) = {
            let (lock, work_cv, idle_cv, _) = &*self.state;
            let mut guard = lock.lock();
            guard.stopping.store(true, Ordering::Release);
            guard.generation = guard.generation.wrapping_add(1).max(1);
            if let Some(cancel) = guard.in_flight_cancel.as_ref() {
                cancel.store(true, Ordering::Release);
            }
            guard.queue.clear();
            guard.queued_set.clear();
            guard.notify_hook = None;
            guard.pending_bytes = 0;
            work_cv.notify_all();
            idle_cv.notify_all();
            (
                std::mem::take(&mut guard.pending_bitmaps),
                std::mem::take(&mut guard.bitmaps),
            )
        };
        let released = pending.len() as u64;
        drop(pending);
        drop(converted);
        self.state
            .3
            .native_released
            .fetch_add(released, Ordering::Relaxed);
    }
}
