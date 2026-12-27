//! Bounded, DPI-aware, thread-deferred system-icon cache (`IconCache.*`).

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use ff_ui_core::seams::icon_lru::IconLru;
use ff_ui_core::ui_theme::{UiDensityProfile, get_ui_density};
use ff_ui_win32::guards::{CoInitGuard, OwnedHicon};
use ff_ui_win32::util::{ShutdownDiagnostics, dpi_scale_for_window, to_wide_null};
use parking_lot::{Condvar, Mutex};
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
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::UI::Shell::{
    SHFILEINFOW, SHGFI_ICON, SHGFI_USEFILEATTRIBUTES, SHGSI_ICON, SHGetFileInfoW,
    SHGetStockIconInfo, SHSTOCKICONINFO, SIID_FOLDER,
};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};
use windows_core::{Interface, PCWSTR};

/// Posted to the owner `HWND` when the background worker finishes resolving an icon.
pub const WM_APP_ICON_READY: u32 = WM_APP + 27;

/// Cache key for the generic folder icon.
pub const K_FOLDER_ICON_KEY: &str = "folder";

const K_MAX_CACHED_BITMAPS: usize = 512;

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

struct SharedState {
    stopping: AtomicBool,
    queue: VecDeque<String>,
    queued_set: HashSet<String>,
    pending_icons: BTreeMap<String, OwnedHicon>,
    bitmaps: BTreeMap<String, ID2D1Bitmap1>,
    lru: IconLru,
    dpi_scale: f32,
    icon_size_dip: f32,
    density_profile: UiDensityProfile,
}

// SAFETY: `SharedState` is synchronized by `Mutex` except `bitmaps` which is only
// accessed on the UI thread (`Get`/`Flush`), while `ID2D1Bitmap1` is COM-refcounted.
unsafe impl Send for SharedState {}

/// Bounded, DPI-aware, thread-deferred system-icon cache.
pub struct IconCache {
    owner: isize,
    state: Arc<(Mutex<SharedState>, Condvar)>,
    worker: Option<JoinHandle<()>>,
    wic_factory: Option<IWICImagingFactory>,
}

impl IconCache {
    #[must_use]
    pub fn new(owner: HWND) -> Self {
        let initial_scale = dpi_scale_for_window(owner);
        let initial_dip = get_ui_density(UiDensityProfile::Compact).icon_size;
        let state = Arc::new((
            Mutex::new(SharedState {
                stopping: AtomicBool::new(false),
                queue: VecDeque::new(),
                queued_set: HashSet::new(),
                pending_icons: BTreeMap::new(),
                bitmaps: BTreeMap::new(),
                lru: IconLru::new(),
                dpi_scale: initial_scale,
                icon_size_dip: initial_dip,
                density_profile: UiDensityProfile::Compact,
            }),
            Condvar::new(),
        ));

        let owner_raw = owner.0 as isize;
        let worker_state = Arc::clone(&state);
        let worker = std::thread::Builder::new()
            .name("ff-icon-cache".to_owned())
            .spawn(move || Self::worker_main(owner_raw, worker_state))
            .ok();

        Self {
            owner: owner_raw,
            state,
            worker,
            wic_factory: None,
        }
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

    /// Queues background icon resolution if not already cached, pending, or queued.
    pub fn prefetch(&self, raw_key: &str) {
        let key = normalize_cache_key(raw_key);
        let (lock, cv) = &*self.state;
        let mut guard = lock.lock();
        if guard.stopping.load(Ordering::Acquire) {
            return;
        }
        if guard.bitmaps.contains_key(&key)
            || guard.pending_icons.contains_key(&key)
            || guard.queued_set.contains(&key)
        {
            return;
        }
        guard.queued_set.insert(key.clone());
        guard.queue.push_back(key);
        cv.notify_one();
    }

    /// Returns the cached `ID2D1Bitmap1` or converts a worker-resolved `HICON` on the UI thread.
    /// Uses cached `dpi_scale` (refreshed on `new()` and `flush()` / `WM_DPICHANGED`) to avoid
    /// per-call `GetDpiForWindow` syscalls during painting.
    pub fn get(&mut self, ctx: &ID2D1DeviceContext, raw_key: &str) -> Option<ID2D1Bitmap1> {
        let key = normalize_cache_key(raw_key);

        {
            let mut guard = self.state.0.lock();
            if let Some(bmp) = guard.bitmaps.get(&key).cloned() {
                guard.lru.touch(&key);
                return Some(bmp);
            }
        }

        let pending_icon = {
            let mut guard = self.state.0.lock();
            guard.pending_icons.remove(&key)
        }?;

        self.convert_pending_icon(ctx, &key, pending_icon)
    }

    /// Drops all cached device-dependent bitmaps (called on `WM_DPICHANGED` or device loss).
    pub fn flush(&self) {
        let owner_hwnd = HWND(self.owner as *mut core::ffi::c_void);
        let mut guard = self.state.0.lock();
        guard.bitmaps.clear();
        guard.lru.clear();
        guard.dpi_scale = dpi_scale_for_window(owner_hwnd);
    }

    #[must_use]
    pub fn dpi_scale(&self) -> f32 {
        self.state.0.lock().dpi_scale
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
        icon: OwnedHicon,
    ) -> Option<ID2D1Bitmap1> {
        let (icon_dip, dpi_scale) = {
            let guard = self.state.0.lock();
            (guard.icon_size_dip, guard.dpi_scale)
        };
        let target_px = ((icon_dip * dpi_scale) + 0.5).max(1.0) as u32;
        let wic = self.ensure_wic_factory()?.clone();

        // SAFETY: Converting `icon` to a 32bppPBGRA WIC bitmap and uploading to Direct2D.
        let d2d_bitmap = unsafe {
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
            ctx.CreateBitmapFromWicBitmap(&converter, Some(&props))
                .ok()?
        };
        drop(icon);

        let mut guard = self.state.0.lock();
        guard.bitmaps.insert(key.to_owned(), d2d_bitmap.clone());
        guard.lru.touch(key);
        for victim in guard.lru.trim_to(K_MAX_CACHED_BITMAPS) {
            guard.bitmaps.remove(&victim);
        }
        Some(d2d_bitmap)
    }

    fn worker_main(owner_raw: isize, state: Arc<(Mutex<SharedState>, Condvar)>) {
        let _co = CoInitGuard::sta();
        let (lock, cv) = &*state;

        loop {
            let key = {
                let mut guard = lock.lock();
                while !guard.stopping.load(Ordering::Acquire) && guard.queue.is_empty() {
                    cv.wait(&mut guard);
                }
                if guard.stopping.load(Ordering::Acquire) {
                    return;
                }
                let Some(k) = guard.queue.pop_front() else {
                    continue;
                };
                guard.queued_set.remove(&k);
                k
            };

            let Some(icon) = Self::resolve_icon(&key) else {
                continue;
            };

            let mut guard = lock.lock();
            if guard.stopping.load(Ordering::Acquire) || guard.pending_icons.contains_key(&key) {
                drop(icon);
                continue;
            }
            guard.pending_icons.insert(key, icon);
            if owner_raw != 0 {
                let hwnd = HWND(owner_raw as *mut core::ffi::c_void);
                // SAFETY: Posting `WM_APP_ICON_READY` while holding `lock` guarantees no post after stop.
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_APP_ICON_READY, WPARAM(0), LPARAM(0));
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

impl Drop for IconCache {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.state;
            let mut guard = lock.lock();
            guard.stopping.store(true, Ordering::Release);
            guard.queue.clear();
            guard.queued_set.clear();
            cv.notify_all();
        }
        if let Some(worker) = self.worker.take() {
            ShutdownDiagnostics::append_shutdown_phase("icon-worker-join", "begin");
            let _ = worker.join();
            ShutdownDiagnostics::append_shutdown_phase("icon-worker-join", "end");
        }
        let mut guard = self.state.0.lock();
        guard.pending_icons.clear();
    }
}
