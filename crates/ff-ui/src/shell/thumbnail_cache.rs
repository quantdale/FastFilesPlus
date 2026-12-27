//! Asynchronous, bounded LRU cache of Windows Shell thumbnails via `IShellItemImageFactory`
//! (`ThumbnailCache.*`). Strictly cloud-placeholder safe (never triggers OneDrive hydration).

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ff_protocol::windows_path::is_same_or_descendant_windows_path;
use ff_ui_core::preview_model::{K_CLOUD_PLACEHOLDER_ATTRIBUTES, is_cloud_placeholder_attributes};
use ff_ui_core::seams::icon_lru::IconLru;
use ff_ui_win32::extended_path::extended_length_path_wide;
use ff_ui_win32::guards::{CoInitGuard, OwnedHandle, OwnedHbitmap};
use ff_ui_win32::util::{ShutdownDiagnostics, to_wide_null};
use parking_lot::{Condvar, Mutex};
use windows::Win32::Foundation::{HWND, LPARAM, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_BITMAP_PROPERTIES1, ID2D1Bitmap1, ID2D1DeviceContext,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::HPALETTE;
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
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};
use windows_core::{Interface, PCWSTR};

/// Posted to owner `HWND` when a background Windows Shell thumbnail finishes loading.
pub const WM_APP_THUMBNAIL_READY: u32 = WM_APP + 58;

const K_MAX_CACHED_THUMBNAILS: usize = 256;
const K_MAX_PENDING_QUEUE: usize = 128;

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

struct Request {
    key: String,
    path: String,
    target_px: u32,
    attributes: u32,
}

struct SharedState {
    stopping: AtomicBool,
    in_flight_path: String,
    in_flight_cancelled: bool,
    queue: VecDeque<Request>,
    queued_set: HashSet<String>,
    failed_set: HashSet<String>,
    pending_bitmaps: BTreeMap<String, OwnedHbitmap>,
    bitmaps: BTreeMap<String, ID2D1Bitmap1>,
    lru: IconLru,
}

// SAFETY: Synchronized via `Mutex`; `ID2D1Bitmap1` is COM-refcounted and only touched on UI thread.
unsafe impl Send for SharedState {}

/// Asynchronous, bounded LRU cache of Windows Shell thumbnails via `IShellItemImageFactory`.
pub struct ThumbnailCache {
    state: Arc<(Mutex<SharedState>, Condvar, Condvar)>,
    worker: Option<JoinHandle<()>>,
    wic_factory: Option<IWICImagingFactory>,
}

impl ThumbnailCache {
    #[must_use]
    pub fn new(owner: HWND) -> Self {
        let state = Arc::new((
            Mutex::new(SharedState {
                stopping: AtomicBool::new(false),
                in_flight_path: String::new(),
                in_flight_cancelled: false,
                queue: VecDeque::new(),
                queued_set: HashSet::new(),
                failed_set: HashSet::new(),
                pending_bitmaps: BTreeMap::new(),
                bitmaps: BTreeMap::new(),
                lru: IconLru::new(),
            }),
            Condvar::new(),
            Condvar::new(),
        ));

        let owner_raw = owner.0 as isize;
        let worker_state = Arc::clone(&state);
        let worker = std::thread::Builder::new()
            .name("ff-thumbnail-cache".to_owned())
            .spawn(move || Self::worker_main(owner_raw, worker_state))
            .ok();

        Self {
            state,
            worker,
            wic_factory: None,
        }
    }

    fn make_cache_key(path: &str, target_px: u32) -> String {
        format!("{target_px}|{path}")
    }

    fn path_from_key(key: &str) -> &str {
        match key.find('|') {
            Some(sep) => &key[sep + 1..],
            None => "",
        }
    }

    /// Queues background thumbnail fetch if not cached, pending, queued, or failed.
    pub fn prefetch(&self, path: &str, target_px: u32, attributes: u32) {
        if path.is_empty() || target_px == 0 {
            return;
        }
        let key = Self::make_cache_key(path, target_px);
        let (lock, work_cv, _) = &*self.state;
        let mut guard = lock.lock();
        if guard.stopping.load(Ordering::Acquire) {
            return;
        }
        if guard.bitmaps.contains_key(&key)
            || guard.pending_bitmaps.contains_key(&key)
            || guard.queued_set.contains(&key)
            || guard.failed_set.contains(&key)
        {
            return;
        }
        if guard.queue.len() >= K_MAX_PENDING_QUEUE
            && let Some(old) = guard.queue.pop_front()
        {
            guard.queued_set.remove(&old.key);
        }
        guard.queued_set.insert(key.clone());
        guard.queue.push_back(Request {
            key,
            path: path.to_owned(),
            target_px,
            attributes,
        });
        work_cv.notify_one();
    }

    /// Returns cached `ID2D1Bitmap1` or converts a pending `HBITMAP` on the UI thread.
    pub fn get(
        &mut self,
        ctx: &ID2D1DeviceContext,
        path: &str,
        target_px: u32,
    ) -> Option<ID2D1Bitmap1> {
        if path.is_empty() || target_px == 0 {
            return None;
        }
        let key = Self::make_cache_key(path, target_px);
        {
            let mut guard = self.state.0.lock();
            if let Some(bmp) = guard.bitmaps.get(&key).cloned() {
                guard.lru.touch(&key);
                return Some(bmp);
            }
        }

        let pending_bmp = {
            let mut guard = self.state.0.lock();
            guard.pending_bitmaps.remove(&key)
        }?;

        self.convert_pending_bitmap(ctx, &key, pending_bmp)
    }

    /// Drops device-dependent D2D bitmaps (called on device loss or DPI change).
    pub fn flush(&self) {
        let mut guard = self.state.0.lock();
        guard.bitmaps.clear();
        guard.lru.clear();
        guard.failed_set.clear();
    }

    /// Releases queued, cached, and in-flight thumbnail state matching `target_paths`
    /// (or descendants) before a file mutation.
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

        let (lock, _, idle_cv) = &*self.state;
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

        guard
            .failed_set
            .retain(|k| !matches_any(Self::path_from_key(k)));

        let pending_victims: Vec<String> = guard
            .pending_bitmaps
            .keys()
            .filter(|k| matches_any(Self::path_from_key(k)))
            .cloned()
            .collect();
        for k in pending_victims {
            guard.pending_bitmaps.remove(&k);
        }

        let bitmap_victims: Vec<String> = guard
            .bitmaps
            .keys()
            .filter(|k| matches_any(Self::path_from_key(k)))
            .cloned()
            .collect();
        for k in bitmap_victims {
            guard.bitmaps.remove(&k);
        }

        if !guard.in_flight_path.is_empty() && matches_any(&guard.in_flight_path) {
            guard.in_flight_cancelled = true;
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
        key: &str,
        hbitmap: OwnedHbitmap,
    ) -> Option<ID2D1Bitmap1> {
        let wic = self.ensure_wic_factory()?.clone();
        // SAFETY: Converting `hbitmap` to 32bppPBGRA WIC bitmap and creating a D2D bitmap.
        let d2d_bitmap = unsafe {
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
            ctx.CreateBitmapFromWicBitmap(&converter, Some(&props))
                .ok()?
        };
        drop(hbitmap);

        let mut guard = self.state.0.lock();
        guard.bitmaps.insert(key.to_owned(), d2d_bitmap.clone());
        guard.lru.touch(key);
        for victim in guard.lru.trim_to(K_MAX_CACHED_THUMBNAILS) {
            guard.bitmaps.remove(&victim);
        }
        Some(d2d_bitmap)
    }

    fn worker_main(owner_raw: isize, state: Arc<(Mutex<SharedState>, Condvar, Condvar)>) {
        let _co = CoInitGuard::sta();
        let (lock, work_cv, idle_cv) = &*state;

        loop {
            let req = {
                let mut guard = lock.lock();
                while !guard.stopping.load(Ordering::Acquire) && guard.queue.is_empty() {
                    work_cv.wait(&mut guard);
                }
                if guard.stopping.load(Ordering::Acquire) {
                    return;
                }
                // LIFO-biased: newest visible items resolve first when scrolling quickly.
                let Some(r) = guard.queue.pop_back() else {
                    continue;
                };
                guard.queued_set.remove(&r.key);
                guard.in_flight_path = r.path.clone();
                guard.in_flight_cancelled = false;
                r
            };

            let bmp = Self::resolve_thumbnail(&req.path, req.target_px, req.attributes);

            let mut guard = lock.lock();
            guard.in_flight_path.clear();
            let cancelled = guard.in_flight_cancelled;
            guard.in_flight_cancelled = false;
            idle_cv.notify_all();

            if guard.stopping.load(Ordering::Acquire) {
                drop(bmp);
                return;
            }
            if cancelled {
                drop(bmp);
                continue;
            }
            let Some(bmp) = bmp else {
                if guard.failed_set.len() >= 1024 {
                    guard.failed_set.clear();
                }
                guard.failed_set.insert(req.key);
                continue;
            };
            if guard.pending_bitmaps.contains_key(&req.key) {
                drop(bmp);
                continue;
            }
            guard.pending_bitmaps.insert(req.key, bmp);
            if owner_raw != 0 {
                let hwnd = HWND(owner_raw as *mut core::ffi::c_void);
                // SAFETY: Posted under `lock` so stop never races with `PostMessageW`.
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_APP_THUMBNAIL_READY, WPARAM(0), LPARAM(0));
                }
            }
        }
    }

    fn resolve_thumbnail(path: &str, target_px: u32, attributes: u32) -> Option<OwnedHbitmap> {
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
        let cache_only = dehydrated || has_cloud_or_reparse_bits;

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
        let hbitmap = unsafe {
            factory
                .GetImage(size, thumb_flags)
                .or_else(|_| factory.GetImage(size, icon_flags))
                .ok()?
        };
        OwnedHbitmap::from_raw(hbitmap)
    }
}

impl Drop for ThumbnailCache {
    fn drop(&mut self) {
        {
            let (lock, work_cv, idle_cv) = &*self.state;
            let mut guard = lock.lock();
            guard.stopping.store(true, Ordering::Release);
            guard.queue.clear();
            guard.queued_set.clear();
            work_cv.notify_all();
            idle_cv.notify_all();
        }
        if let Some(worker) = self.worker.take() {
            ShutdownDiagnostics::append_shutdown_phase("thumbnail-worker-join", "begin");
            let _ = worker.join();
            ShutdownDiagnostics::append_shutdown_phase("thumbnail-worker-join", "end");
        }
        let mut guard = self.state.0.lock();
        guard.pending_bitmaps.clear();
    }
}
