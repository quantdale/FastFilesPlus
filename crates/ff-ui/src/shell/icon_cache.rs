//! Bounded, DPI-aware, thread-deferred system-icon cache (`IconCache.*`),
//! bounding queued requests, active in-flight extraction, pending native `HICON` handles,
//! and converted Direct2D bitmaps through teardown (H1-H2).

use crate::app_messages::WM_APP_ICON_READY;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use ff_ui_core::seams::icon_lru::IconLru;
use ff_ui_core::ui_theme::{UiDensityProfile, get_ui_density};
use ff_ui_win32::guards::{CoInitGuard, OwnedHicon};
use ff_ui_win32::util::{dpi_scale_for_window, to_wide_null};
use parking_lot::{Condvar, Mutex};

use crate::worker_lane::{K_IMAGE_WORKER_IDLE, WorkerPool};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_BITMAP_PROPERTIES1, ID2D1Bitmap1, ID2D1DeviceContext,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmapSource, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapInterpolationModeHighQualityCubic,
    WICBitmapPaletteTypeCustom,
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, GetDriveTypeW,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::UI::Shell::{
    SHFILEINFOW, SHGFI_ICON, SHGFI_USEFILEATTRIBUTES, SHGSI_ICON, SHGetFileInfoW,
    SHGetStockIconInfo, SHSTOCKICONID, SHSTOCKICONINFO, SIID_DRIVECD, SIID_DRIVEFIXED,
    SIID_DRIVENET, SIID_DRIVEREMOVE, SIID_FOLDER,
};
use windows::Win32::UI::WindowsAndMessaging::{IsWindow, PostMessageW};
use windows_core::{Interface, PCWSTR};

/// Cache key for the generic folder icon.
pub const K_FOLDER_ICON_KEY: &str = "folder";

pub const K_MAX_CACHED_BITMAPS: usize = 512;
pub const K_MAX_PENDING_ICON_QUEUE: usize = 128;
pub const K_MAX_PENDING_ICONS: usize = 64;
pub const K_MAX_FAILED_ICONS: usize = 256;

/// Resource limits enforced across every stage of the icon pipeline (H1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IconCacheBudget {
    pub max_queued: usize,
    pub max_pending_handles: usize,
    pub max_converted_bitmaps: usize,
    pub max_failed_entries: usize,
}

impl Default for IconCacheBudget {
    fn default() -> Self {
        Self {
            max_queued: K_MAX_PENDING_ICON_QUEUE,
            max_pending_handles: K_MAX_PENDING_ICONS,
            max_converted_bitmaps: K_MAX_CACHED_BITMAPS,
            max_failed_entries: K_MAX_FAILED_ICONS,
        }
    }
}

/// Live and peak telemetry for verifying H1-H2 budgets, deduplication, and cleanup.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IconCacheMetrics {
    pub queued_count: usize,
    pub active_count: usize,
    pub pending_count: usize,
    pub converted_count: usize,
    pub failed_count: usize,
    pub peak_queued_count: usize,
    pub peak_pending_count: usize,
    pub peak_converted_count: usize,
    pub resolutions_started: u64,
    pub resolutions_succeeded: u64,
    pub resolutions_failed: u64,
    pub duplicate_suppressed: u64,
    pub evicted_queued: u64,
    pub evicted_pending_handles: u64,
    pub ready_posts: u64,
    pub ready_coalesced: u64,
    pub ready_post_failures: u64,
    pub native_acquired: u64,
    pub native_released: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
}

/// Custom icon resolver callback (for deterministic testing).
pub type IconResolver = Arc<dyn Fn(&str, &AtomicBool) -> Option<OwnedHicon> + Send + Sync>;

/// Optional custom ready-signal notifier override (returns `true` on simulated post success).
pub type IconNotifyHook = Arc<dyn Fn(u64) -> bool + Send + Sync>;

/// Normalizes an extension into an icon cache key (`.txt` -> `.txt`, `txt` -> `.txt`, `""` -> `""`).
#[must_use]
pub fn icon_key_for_extension(extension: &str) -> String {
    if extension.is_empty() {
        String::new()
    } else if extension.starts_with('.') {
        extension.to_owned()
    } else {
        format!(".{extension}")
    }
}

fn normalize_cache_key(key: &str) -> String {
    key.to_lowercase()
}

struct IconRequest {
    key: String,
    generation: u64,
    touched_seq: u64,
}

struct PendingIconEntry {
    icon: OwnedHicon,
    last_touched_seq: u64,
}

#[derive(Default)]
struct IconMetricsCounters {
    peak_queued_count: AtomicUsize,
    peak_pending_count: AtomicUsize,
    peak_converted_count: AtomicUsize,
    resolutions_started: AtomicU64,
    resolutions_succeeded: AtomicU64,
    resolutions_failed: AtomicU64,
    duplicate_suppressed: AtomicU64,
    evicted_queued: AtomicU64,
    evicted_pending_handles: AtomicU64,
    ready_posts: AtomicU64,
    ready_coalesced: AtomicU64,
    ready_post_failures: AtomicU64,
    native_acquired: AtomicU64,
    native_released: AtomicU64,
    cache_hits: AtomicU64,
    cache_misses: AtomicU64,
}

struct SharedState {
    stopping: AtomicBool,
    worker_alive: bool,
    generation: u64,
    access_seq: u64,
    wake_posted: bool,
    budget: IconCacheBudget,
    notify_hook: Option<IconNotifyHook>,

    in_flight_key: Option<String>,
    in_flight_touched_seq: u64,
    in_flight_cancel: Option<Arc<AtomicBool>>,

    queue: VecDeque<IconRequest>,
    queued_set: HashSet<String>,

    failed_set: HashSet<String>,
    failed_order: VecDeque<String>,

    pending_icons: BTreeMap<String, PendingIconEntry>,
    bitmaps: BTreeMap<String, ID2D1Bitmap1>,
    lru: IconLru,
    dpi_scale: f32,
    icon_size_dip: f32,
    density_profile: UiDensityProfile,
}

impl SharedState {
    fn next_seq(&mut self) -> u64 {
        self.access_seq = self.access_seq.wrapping_add(1).max(1);
        self.access_seq
    }

    fn record_failed(&mut self, key: String) {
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

    fn evict_stale_pending_if_needed(
        &mut self,
        evicted: &mut Vec<OwnedHicon>,
        counters: &IconMetricsCounters,
    ) {
        let max_handles = self.budget.max_pending_handles.max(1);
        while self.pending_icons.len() >= max_handles {
            let victim_key = self
                .pending_icons
                .iter()
                .min_by_key(|(_, entry)| entry.last_touched_seq)
                .map(|(k, _)| k.clone());
            let Some(victim_key) = victim_key else {
                break;
            };
            if let Some(victim) = self.pending_icons.remove(&victim_key) {
                counters
                    .evicted_pending_handles
                    .fetch_add(1, Ordering::Relaxed);
                evicted.push(victim.icon);
            }
        }
    }
}

// SAFETY: `SharedState` is synchronized by `Mutex` except `bitmaps` which is only
// accessed on the UI thread (`Get`/`Flush`), while `ID2D1Bitmap1` is COM-refcounted.
unsafe impl Send for SharedState {}

type CacheState = Arc<(Mutex<SharedState>, Condvar, IconMetricsCounters)>;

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

/// Bounded, DPI-aware, thread-deferred system-icon cache.
///
/// The extraction worker starts with the first request and is never joined: a resolver that
/// ignores cancellation cannot hold up window destruction (H10).
pub struct IconCache {
    owner: isize,
    state: CacheState,
    pool: WorkerPool,
    resolver: Option<IconResolver>,
    wic_factory: Option<IWICImagingFactory>,
}

impl IconCache {
    #[must_use]
    pub fn new(owner: HWND) -> Self {
        Self::with_budget_and_resolver(owner, IconCacheBudget::default(), None)
    }

    /// Creates an `IconCache` with explicit resource budgets and an optional custom resolver.
    #[must_use]
    pub fn with_budget_and_resolver(
        owner: HWND,
        budget: IconCacheBudget,
        resolver: Option<IconResolver>,
    ) -> Self {
        Self::with_pool(owner, budget, resolver, WorkerPool::images())
    }

    /// As [`Self::with_budget_and_resolver`], admitting the worker through `pool`.
    #[must_use]
    pub fn with_pool(
        owner: HWND,
        budget: IconCacheBudget,
        resolver: Option<IconResolver>,
        pool: WorkerPool,
    ) -> Self {
        let initial_scale = dpi_scale_for_window(owner);
        let initial_dip = get_ui_density(UiDensityProfile::Compact).icon_size;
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
                in_flight_touched_seq: 0,
                in_flight_cancel: None,
                queue: VecDeque::new(),
                queued_set: HashSet::new(),
                failed_set: HashSet::new(),
                failed_order: VecDeque::new(),
                pending_icons: BTreeMap::new(),
                bitmaps: BTreeMap::new(),
                lru: IconLru::new(),
                dpi_scale: initial_scale,
                icon_size_dip: initial_dip,
                density_profile: UiDensityProfile::Compact,
            }),
            Condvar::new(),
            IconMetricsCounters::default(),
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
        guard.worker_alive = self.pool.start("ff-icon-cache", move || {
            let mut exit = WorkerExitGuard {
                state: Arc::clone(&state),
                signed_off: false,
            };
            exit.signed_off = Self::worker_main(owner, state, resolver);
        });
    }

    pub fn set_notify_hook(&self, hook: Option<IconNotifyHook>) {
        self.state.0.lock().notify_hook = hook;
    }

    pub fn set_density_profile(&mut self, profile: UiDensityProfile) {
        let mut guard = self.state.0.lock();
        if guard.density_profile != profile {
            guard.density_profile = profile;
            guard.icon_size_dip = get_ui_density(profile).icon_size;
            guard.bitmaps.clear();
            guard.lru.clear();
        }
    }

    /// Queues background icon resolution if not already cached, pending, active, queued, or failed.
    pub fn prefetch(&self, raw_key: &str) {
        let key = normalize_cache_key(raw_key);
        let (lock, cv, counters) = &*self.state;
        let mut guard = lock.lock();
        if guard.stopping.load(Ordering::Acquire) {
            return;
        }
        self.ensure_worker(&mut guard);
        let seq = guard.next_seq();
        if guard.bitmaps.contains_key(&key) {
            guard.lru.touch(&key);
            return;
        }
        if let Some(pending) = guard.pending_icons.get_mut(&key) {
            pending.last_touched_seq = seq;
            return;
        }
        // Single-owner deduplication (H2): never re-enqueue a key currently resolving in-flight.
        if guard.in_flight_key.as_deref() == Some(key.as_str()) {
            guard.in_flight_touched_seq = seq;
            counters
                .duplicate_suppressed
                .fetch_add(1, Ordering::Relaxed);
            return;
        }
        if guard.queued_set.contains(&key) {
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
        guard.queue.push_back(IconRequest {
            key,
            generation,
            touched_seq: seq,
        });
        counters
            .peak_queued_count
            .fetch_max(guard.queue.len(), Ordering::Relaxed);
        self.ensure_worker(&mut guard);
        cv.notify_one();
    }

    /// Acknowledges a coalesced `WM_APP_ICON_READY` wake before repainting (H2).
    /// Returns `true` if pending icons are waiting for UI conversion.
    #[must_use]
    pub fn acknowledge_ready_signal(&self) -> bool {
        let mut guard = self.state.0.lock();
        guard.wake_posted = false;
        !guard.pending_icons.is_empty()
    }

    /// Returns the cached `ID2D1Bitmap1` or converts a worker-resolved `HICON` on the UI thread.
    /// Uses cached `dpi_scale` (refreshed on `new()` and `flush()` / `WM_DPICHANGED`) to avoid
    /// per-call `GetDpiForWindow` syscalls during painting.
    pub fn get(&mut self, ctx: &ID2D1DeviceContext, raw_key: &str) -> Option<ID2D1Bitmap1> {
        let key = normalize_cache_key(raw_key);
        let expected_gen;
        let pending_icon = {
            let mut guard = self.state.0.lock();
            expected_gen = guard.generation;
            if let Some(bmp) = guard.bitmaps.get(&key).cloned() {
                guard.lru.touch(&key);
                self.state.2.cache_hits.fetch_add(1, Ordering::Relaxed);
                return Some(bmp);
            }
            if let Some(entry) = guard.pending_icons.remove(&key) {
                if guard.pending_icons.is_empty() {
                    guard.wake_posted = false;
                }
                Some(entry.icon)
            } else {
                self.state.2.cache_misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }?;

        self.convert_pending_icon(ctx, &key, expected_gen, pending_icon)
    }

    /// Consumes a pending native `HICON` without D2D upload (for headless tests).
    #[must_use]
    pub fn take_pending_handle_for_test(&self, raw_key: &str) -> bool {
        let key = normalize_cache_key(raw_key);
        let removed = {
            let mut guard = self.state.0.lock();
            if let Some(entry) = guard.pending_icons.remove(&key) {
                if guard.pending_icons.is_empty() {
                    guard.wake_posted = false;
                }
                Some(entry.icon)
            } else {
                None
            }
        };
        if let Some(icon) = removed {
            drop(icon);
            self.state.2.native_released.fetch_add(1, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    /// Drops all cached device-dependent bitmaps, retires pending native handles, and
    /// invalidates in-flight/queued work from the prior generation (device loss / DPI / teardown).
    pub fn flush(&self) {
        let owner_hwnd = HWND(self.owner as *mut core::ffi::c_void);
        let drained: Vec<OwnedHicon> = {
            let mut guard = self.state.0.lock();
            guard.generation = guard.generation.wrapping_add(1).max(1);
            guard.wake_posted = false;
            guard.bitmaps.clear();
            guard.lru.clear();
            guard.failed_set.clear();
            guard.failed_order.clear();
            guard.queue.clear();
            guard.queued_set.clear();
            if let Some(cancel) = guard.in_flight_cancel.as_ref() {
                cancel.store(true, Ordering::Release);
            }
            guard.dpi_scale = dpi_scale_for_window(owner_hwnd);
            std::mem::take(&mut guard.pending_icons)
                .into_values()
                .map(|e| e.icon)
                .collect()
        };
        if !drained.is_empty() {
            let count = drained.len() as u64;
            drop(drained);
            self.state
                .2
                .native_released
                .fetch_add(count, Ordering::Relaxed);
        }
    }

    #[must_use]
    pub fn dpi_scale(&self) -> f32 {
        self.state.0.lock().dpi_scale
    }

    #[must_use]
    pub fn metrics(&self) -> IconCacheMetrics {
        let (lock, _, counters) = &*self.state;
        let guard = lock.lock();
        IconCacheMetrics {
            queued_count: guard.queue.len(),
            active_count: usize::from(guard.in_flight_key.is_some()),
            pending_count: guard.pending_icons.len(),
            converted_count: guard.bitmaps.len(),
            failed_count: guard.failed_set.len(),
            peak_queued_count: counters.peak_queued_count.load(Ordering::Relaxed),
            peak_pending_count: counters.peak_pending_count.load(Ordering::Relaxed),
            peak_converted_count: counters.peak_converted_count.load(Ordering::Relaxed),
            resolutions_started: counters.resolutions_started.load(Ordering::Relaxed),
            resolutions_succeeded: counters.resolutions_succeeded.load(Ordering::Relaxed),
            resolutions_failed: counters.resolutions_failed.load(Ordering::Relaxed),
            duplicate_suppressed: counters.duplicate_suppressed.load(Ordering::Relaxed),
            evicted_queued: counters.evicted_queued.load(Ordering::Relaxed),
            evicted_pending_handles: counters.evicted_pending_handles.load(Ordering::Relaxed),
            ready_posts: counters.ready_posts.load(Ordering::Relaxed),
            ready_coalesced: counters.ready_coalesced.load(Ordering::Relaxed),
            ready_post_failures: counters.ready_post_failures.load(Ordering::Relaxed),
            native_acquired: counters.native_acquired.load(Ordering::Relaxed),
            native_released: counters.native_released.load(Ordering::Relaxed),
            cache_hits: counters.cache_hits.load(Ordering::Relaxed),
            cache_misses: counters.cache_misses.load(Ordering::Relaxed),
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

    fn convert_pending_icon(
        &mut self,
        ctx: &ID2D1DeviceContext,
        key: &str,
        expected_gen: u64,
        icon: OwnedHicon,
    ) -> Option<ID2D1Bitmap1> {
        let (icon_dip, dpi_scale) = {
            let guard = self.state.0.lock();
            (guard.icon_size_dip, guard.dpi_scale)
        };
        let target_px = ((icon_dip * dpi_scale) + 0.5).max(1.0) as u32;

        let converted = (|| -> Option<ID2D1Bitmap1> {
            let wic = self.ensure_wic_factory()?.clone();
            // SAFETY: Converting `icon` to a 32bppPBGRA WIC bitmap and uploading to Direct2D.
            unsafe {
                let source_bmp = wic.CreateBitmapFromHICON(icon.as_raw()).ok()?;
                let mut src_w = 0u32;
                let mut src_h = 0u32;
                let _ = source_bmp.GetSize(&mut src_w, &mut src_h);
                let mut source: IWICBitmapSource = source_bmp.cast().ok()?;
                if (src_w != target_px || src_h != target_px)
                    && let Ok(scaler) = wic.CreateBitmapScaler()
                    && scaler
                        .Initialize(
                            &source,
                            target_px,
                            target_px,
                            WICBitmapInterpolationModeHighQualityCubic,
                        )
                        .is_ok()
                {
                    source = scaler.cast().ok()?;
                }
                let converter = wic.CreateFormatConverter().ok()?;
                converter
                    .Initialize(
                        &source,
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

        // Always release the native HICON exactly once whether conversion succeeded or failed.
        drop(icon);
        self.state.2.native_released.fetch_add(1, Ordering::Relaxed);

        let d2d_bitmap = converted?;

        let mut guard = self.state.0.lock();
        if guard.stopping.load(Ordering::Acquire) || guard.generation != expected_gen {
            return None;
        }
        guard.bitmaps.insert(key.to_owned(), d2d_bitmap.clone());
        guard.lru.touch(key);
        let max_converted = guard.budget.max_converted_bitmaps.max(1);
        for victim in guard.lru.trim_to(max_converted) {
            guard.bitmaps.remove(&victim);
        }
        self.state
            .2
            .peak_converted_count
            .fetch_max(guard.bitmaps.len(), Ordering::Relaxed);
        Some(d2d_bitmap)
    }

    /// Returns whether the worker left because nothing was asked of it for a while.
    fn worker_main(owner_raw: isize, state: CacheState, resolver: Option<IconResolver>) -> bool {
        let _co = CoInitGuard::sta();
        let (lock, cv, counters) = &*state;

        loop {
            let (req, cancel_flag) = {
                let mut guard = lock.lock();
                while !guard.stopping.load(Ordering::Acquire) && guard.queue.is_empty() {
                    let idle = cv.wait_for(&mut guard, K_IMAGE_WORKER_IDLE).timed_out();
                    if idle && guard.queue.is_empty() {
                        guard.worker_alive = false;
                        return true;
                    }
                }
                if guard.stopping.load(Ordering::Acquire) {
                    return false;
                }
                // LIFO-biased: newest visible extensions resolve first under scroll churn.
                let Some(r) = guard.queue.pop_back() else {
                    continue;
                };
                guard.queued_set.remove(&r.key);
                if r.generation != guard.generation {
                    continue;
                }
                let cancel = Arc::new(AtomicBool::new(false));
                guard.in_flight_key = Some(r.key.clone());
                guard.in_flight_touched_seq = r.touched_seq;
                guard.in_flight_cancel = Some(Arc::clone(&cancel));
                (r, cancel)
            };

            counters.resolutions_started.fetch_add(1, Ordering::Relaxed);
            // A resolver that unwinds counts as a failed resolution of this key.
            let icon = catch_unwind(AssertUnwindSafe(|| match resolver.as_ref() {
                Some(custom) => custom(&req.key, &cancel_flag),
                None => Self::resolve_icon(&req.key),
            }))
            .unwrap_or_default();
            if icon.is_some() {
                counters.native_acquired.fetch_add(1, Ordering::Relaxed);
                counters
                    .resolutions_succeeded
                    .fetch_add(1, Ordering::Relaxed);
            } else {
                counters.resolutions_failed.fetch_add(1, Ordering::Relaxed);
            }

            let mut evicted: Vec<OwnedHicon> = Vec::new();
            let mut posted = None;
            let mut hook_call: Option<(IconNotifyHook, u64)> = None;

            {
                let mut guard = lock.lock();
                let effective_seq = guard.in_flight_touched_seq.max(req.touched_seq);
                guard.in_flight_key = None;
                guard.in_flight_touched_seq = 0;
                guard.in_flight_cancel = None;

                let retired = guard.stopping.load(Ordering::Acquire)
                    || cancel_flag.load(Ordering::Acquire)
                    || req.generation != guard.generation;

                if retired {
                    if let Some(ic) = icon {
                        evicted.push(ic);
                    }
                } else if let Some(ic) = icon {
                    if guard.pending_icons.contains_key(&req.key)
                        || guard.bitmaps.contains_key(&req.key)
                    {
                        evicted.push(ic);
                    } else {
                        guard.evict_stale_pending_if_needed(&mut evicted, counters);
                        guard.pending_icons.insert(
                            req.key,
                            PendingIconEntry {
                                icon: ic,
                                last_touched_seq: effective_seq,
                            },
                        );
                        counters
                            .peak_pending_count
                            .fetch_max(guard.pending_icons.len(), Ordering::Relaxed);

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
                                            WM_APP_ICON_READY,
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
                    let owner_dead = owner_raw == 0 || {
                        let hwnd = HWND(owner_raw as *mut core::ffi::c_void);
                        // SAFETY: Querying Win32 validity of owner HWND after failed PostMessageW.
                        !unsafe { IsWindow(Some(hwnd)).as_bool() }
                    };
                    let drained: Vec<OwnedHicon> = {
                        let mut guard = lock.lock();
                        guard.wake_posted = false;
                        if owner_dead || guard.stopping.load(Ordering::Acquire) {
                            std::mem::take(&mut guard.pending_icons)
                                .into_values()
                                .map(|e| e.icon)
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

    fn resolve_icon(key: &str) -> Option<OwnedHicon> {
        let mut info = SHFILEINFOW::default();
        if key == K_FOLDER_ICON_KEY {
            let wide = to_wide_null("folder");
            // SAFETY: `SHGFI_USEFILEATTRIBUTES` avoids touching the filesystem.
            let res = unsafe {
                SHGetFileInfoW(
                    PCWSTR(wide.as_ptr()),
                    FILE_ATTRIBUTE_DIRECTORY,
                    Some(&mut info),
                    std::mem::size_of::<SHFILEINFOW>() as u32,
                    SHGFI_ICON | SHGFI_USEFILEATTRIBUTES,
                )
            };
            if res != 0
                && let Some(icon) = OwnedHicon::from_raw(info.hIcon)
            {
                return Some(icon);
            }
            let mut stock = SHSTOCKICONINFO {
                cbSize: std::mem::size_of::<SHSTOCKICONINFO>() as u32,
                ..Default::default()
            };
            // SAFETY: Fallback stock folder icon (`SIID_FOLDER`), disk-free.
            if unsafe { SHGetStockIconInfo(SIID_FOLDER, SHGSI_ICON, &mut stock) }.is_ok() {
                return OwnedHicon::from_raw(stock.hIcon);
            }
            return None;
        }

        if let Some(id) = drive_stock_icon(key) {
            let mut stock = SHSTOCKICONINFO {
                cbSize: std::mem::size_of::<SHSTOCKICONINFO>() as u32,
                ..Default::default()
            };
            // SAFETY: `stock` is sized as required; stock icons need no access to the drive.
            unsafe { SHGetStockIconInfo(id, SHGSI_ICON, &mut stock) }.ok()?;
            return OwnedHicon::from_raw(stock.hIcon);
        }

        let pseudo = if key.is_empty() {
            "file".to_owned()
        } else if key.starts_with('.') {
            format!("file{key}")
        } else {
            format!("file.{key}")
        };
        let wide = to_wide_null(&pseudo);
        // SAFETY: `SHGFI_USEFILEATTRIBUTES` resolves extension icons without disk I/O.
        let res = unsafe {
            SHGetFileInfoW(
                PCWSTR(wide.as_ptr()),
                FILE_ATTRIBUTE_NORMAL,
                Some(&mut info),
                std::mem::size_of::<SHFILEINFOW>() as u32,
                SHGFI_ICON | SHGFI_USEFILEATTRIBUTES,
            )
        };
        if res != 0 {
            OwnedHicon::from_raw(info.hIcon)
        } else {
            None
        }
    }
}

/// Stock icon for a drive root key such as `C:\`, or `None` for any other key.
fn drive_stock_icon(key: &str) -> Option<SHSTOCKICONID> {
    let &[letter, b':', b'\\'] = key.as_bytes() else {
        return None;
    };
    if !letter.is_ascii_alphabetic() {
        return None;
    }
    let wide = to_wide_null(key);
    // SAFETY: `wide` is NUL-terminated UTF-16.
    Some(match unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) } {
        2 => SIID_DRIVEREMOVE,
        4 => SIID_DRIVENET,
        5 => SIID_DRIVECD,
        _ => SIID_DRIVEFIXED,
    })
}

impl Drop for IconCache {
    fn drop(&mut self) {
        // Release converted bitmaps here, on the UI thread that owns the device context: the
        // worker may hold the last reference to the shared state.
        let (pending, converted) = {
            let (lock, cv, _) = &*self.state;
            let mut guard = lock.lock();
            guard.stopping.store(true, Ordering::Release);
            guard.generation = guard.generation.wrapping_add(1).max(1);
            if let Some(cancel) = guard.in_flight_cancel.as_ref() {
                cancel.store(true, Ordering::Release);
            }
            guard.queue.clear();
            guard.queued_set.clear();
            guard.notify_hook = None;
            cv.notify_all();
            (
                std::mem::take(&mut guard.pending_icons),
                std::mem::take(&mut guard.bitmaps),
            )
        };
        let released = pending.len() as u64;
        drop(pending);
        drop(converted);
        self.state
            .2
            .native_released
            .fetch_add(released, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod drive_icon_tests {
    use super::*;

    /// A window that needs no more Icons must not keep the last place from another one.
    #[test]
    fn an_idle_worker_gives_its_place_to_another_window_and_starts_again() {
        let pool = WorkerPool::new(
            1,
            crate::worker_lane::WorkerLifetimeConfig::default().spawner,
        );
        let cache = || {
            IconCache::with_pool(
                HWND::default(),
                IconCacheBudget::default(),
                Some(Arc::new(|_, _| None)),
                pool.clone(),
            )
        };
        let resolved = |cache: &IconCache, name: &str, count: u64| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while cache.state.2.resolutions_started.load(Ordering::Relaxed) < count {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{name} was not resolved"
                );
                cache.prefetch(name);
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };
        let (first, second) = (cache(), cache());
        resolved(&first, "one", 1);
        resolved(&second, "two", 1);
        resolved(&first, "three", 2);
    }

    #[test]
    fn only_drive_roots_use_a_drive_icon() {
        assert_eq!(drive_stock_icon(r"C:\"), Some(SIID_DRIVEFIXED));
        for key in ["", "txt", K_FOLDER_ICON_KEY, "C:", r"C:\Users", r"1:\"] {
            assert_eq!(drive_stock_icon(key), None, "{key}");
        }
    }
}
