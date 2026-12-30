//! Direct3D 11 + DXGI + Direct2D 1.1 + DirectWrite + DirectComposition + WIC renderer (`Renderer.*`).

use std::ffi::c_void;
use std::sync::OnceLock;

use ff_ui_core::ui_theme::UiMetrics;
use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1,
    D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_FACTORY_OPTIONS, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory, ID2D1Bitmap1, ID2D1Brush, ID2D1Device,
    ID2D1DeviceContext, ID2D1Factory1, ID2D1SolidColorBrush,
};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_REGULAR, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_PIXEL_GEOMETRY_FLAT, DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER,
    DWRITE_WORD_WRAPPING_NO_WRAP, DWriteCreateFactory, IDWriteFactory, IDWriteFontCollection,
    IDWriteRenderingParams, IDWriteTextFormat,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT,
    IDXGIDevice, IDXGIDevice3, IDXGIFactory2, IDXGISurface, IDXGISwapChain1,
};
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromWindow};
use windows::Win32::Graphics::Imaging::D2D::IWICImagingFactory2;
use windows::Win32::Graphics::Imaging::{CLSID_WICImagingFactory, IWICImagingFactory};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, IsWindow};
use windows_core::{BOOL, HSTRING, Interface};

/// `D2DERR_RECREATE_TARGET` (`0x8899000C`) HRESULT value.
const K_D2DERR_RECREATE_TARGET: i32 = 0x8899_000Cu32 as i32;

/// Typography and icon font styles cached by [`D2DRenderer`].
#[repr(usize)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextStyle {
    Caption = 0,
    Body = 1,
    BodySemibold = 2,
    Subtitle = 3,
    Title = 4,
    Icon10 = 5,
    Icon12 = 6,
    Icon14 = 7,
    Icon16 = 8,
    Icon20 = 9,
    Icon24 = 10,
    Icon40 = 11,
}

pub const K_TEXT_STYLE_COUNT: usize = 12;

/// Probes `IDWriteFontCollection` once for `"Segoe UI Variable Text"` -> `"Segoe UI Variable"` -> `"Segoe UI"`.
#[must_use]
pub fn resolve_ui_text_font_family(dwrite_factory: Option<&IDWriteFactory>) -> &'static str {
    static TEXT_FAMILY: OnceLock<&'static str> = OnceLock::new();
    TEXT_FAMILY.get_or_init(|| {
        let owned;
        let factory = match dwrite_factory {
            Some(f) => f,
            None => {
                // SAFETY: Creating a shared DirectWrite factory for one-time font probing.
                let Ok(f) =
                    (unsafe { DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED) })
                else {
                    return "Segoe UI";
                };
                owned = f;
                &owned
            }
        };
        let mut collection: Option<IDWriteFontCollection> = None;
        // SAFETY: `factory` is a valid `IDWriteFactory`.
        if unsafe { factory.GetSystemFontCollection(&mut collection, false) }.is_err() {
            return "Segoe UI";
        }
        let Some(collection) = collection else {
            return "Segoe UI";
        };
        let mut index = 0u32;
        let mut exists = BOOL::default();
        let var_text = HSTRING::from("Segoe UI Variable Text");
        // SAFETY: Querying system font collection for Windows 11 variable UI font.
        if unsafe { collection.FindFamilyName(&var_text, &mut index, &mut exists) }.is_ok()
            && exists.as_bool()
        {
            return "Segoe UI Variable Text";
        }
        let var_base = HSTRING::from("Segoe UI Variable");
        // SAFETY: Fallback probe for `"Segoe UI Variable"`.
        if unsafe { collection.FindFamilyName(&var_base, &mut index, &mut exists) }.is_ok()
            && exists.as_bool()
        {
            return "Segoe UI Variable";
        }
        "Segoe UI"
    })
}

/// Probes `IDWriteFontCollection` once for `"Segoe Fluent Icons"` -> `"Segoe MDL2 Assets"`.
#[must_use]
pub fn resolve_ui_icon_font_family(dwrite_factory: Option<&IDWriteFactory>) -> &'static str {
    static ICON_FAMILY: OnceLock<&'static str> = OnceLock::new();
    ICON_FAMILY.get_or_init(|| {
        let owned;
        let factory = match dwrite_factory {
            Some(f) => f,
            None => {
                // SAFETY: Creating a shared DirectWrite factory for one-time icon font probing.
                let Ok(f) =
                    (unsafe { DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED) })
                else {
                    return "Segoe MDL2 Assets";
                };
                owned = f;
                &owned
            }
        };
        let mut collection: Option<IDWriteFontCollection> = None;
        // SAFETY: `factory` is a valid `IDWriteFactory`.
        if unsafe { factory.GetSystemFontCollection(&mut collection, false) }.is_err() {
            return "Segoe MDL2 Assets";
        }
        let Some(collection) = collection else {
            return "Segoe MDL2 Assets";
        };
        let mut index = 0u32;
        let mut exists = BOOL::default();
        let fluent = HSTRING::from("Segoe Fluent Icons");
        // SAFETY: Querying system font collection for `"Segoe Fluent Icons"`.
        if unsafe { collection.FindFamilyName(&fluent, &mut index, &mut exists) }.is_ok()
            && exists.as_bool()
        {
            return "Segoe Fluent Icons";
        }
        "Segoe MDL2 Assets"
    })
}

/// Direct3D 11 / DXGI / Direct2D 1.1 / DirectWrite / DirectComposition / WIC renderer
/// bound to a single `HWND` with grayscale AA and automatic device-loss recovery.
pub struct D2DRenderer {
    d3d_device: Option<ID3D11Device>,
    dxgi_device: Option<IDXGIDevice>,
    d2d_factory: Option<ID2D1Factory1>,
    d2d_device: Option<ID2D1Device>,
    d2d_context: Option<ID2D1DeviceContext>,
    dwrite_factory: Option<IDWriteFactory>,
    wic_factory: Option<IWICImagingFactory>,
    shared_brush: Option<ID2D1SolidColorBrush>,
    shared_brush_base: Option<ID2D1Brush>,
    last_brush_color: Option<[u32; 4]>,
    text_formats: [Option<IDWriteTextFormat>; K_TEXT_STYLE_COUNT],

    dxgi_factory: Option<IDXGIFactory2>,
    swap_chain: Option<IDXGISwapChain1>,
    dcomp_device: Option<IDCompositionDevice>,
    dcomp_target: Option<IDCompositionTarget>,
    dcomp_visual: Option<IDCompositionVisual>,

    hwnd: HWND,
    width: u32,
    height: u32,
    dpi_scale: f32,
    mica_active: bool,
    device_recreated: bool,
}

impl Default for D2DRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl D2DRenderer {
    #[must_use]
    pub fn new() -> Self {
        Self {
            d3d_device: None,
            dxgi_device: None,
            d2d_factory: None,
            d2d_device: None,
            d2d_context: None,
            dwrite_factory: None,
            wic_factory: None,
            shared_brush: None,
            shared_brush_base: None,
            last_brush_color: None,
            text_formats: Default::default(),
            dxgi_factory: None,
            swap_chain: None,
            dcomp_device: None,
            dcomp_target: None,
            dcomp_visual: None,
            hwnd: HWND::default(),
            width: 1,
            height: 1,
            dpi_scale: 1.0,
            mica_active: false,
            device_recreated: false,
        }
    }

    /// Initializes the full D3D11/DXGI/D2D/DirectComposition device chain for `hwnd`.
    pub fn initialize(&mut self, hwnd: HWND) -> bool {
        self.hwnd = hwnd;
        let mut client_rect = RECT::default();
        // SAFETY: `client_rect` is valid stack storage for `GetClientRect`.
        let _ = unsafe { GetClientRect(hwnd, &mut client_rect) };
        let raw_w = client_rect.right - client_rect.left;
        let raw_h = client_rect.bottom - client_rect.top;
        // Minimized launches report 0x0; clamp to >= 1x1 so CreateSwapChainForComposition succeeds.
        self.width = raw_w.max(1) as u32;
        self.height = raw_h.max(1) as u32;
        self.create_device_chain()
    }

    /// Creates the whole chain or nothing: `begin_frame` tries again only while there is no
    /// device context, so one left over from a failed attempt would keep the window blank.
    fn create_device_chain(&mut self) -> bool {
        self.release_device_chain();
        let created = self.try_create_device_chain();
        if !created {
            self.release_device_chain();
        }
        created
    }

    fn release_device_chain(&mut self) {
        self.shared_brush_base = None;
        self.shared_brush = None;
        self.last_brush_color = None;
        self.d2d_context = None;
        self.d2d_device = None;
        self.dxgi_device = None;
        self.d3d_device = None;
        self.swap_chain = None;
        self.dcomp_visual = None;
        self.dcomp_target = None;
        self.dcomp_device = None;
        self.dxgi_factory = None;
    }

    fn try_create_device_chain(&mut self) -> bool {
        self.width = self.width.max(1);
        self.height = self.height.max(1);

        let mut d3d_device: Option<ID3D11Device> = None;
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
        // SAFETY: Creating a BGRA-capable D3D11 hardware device, falling back to WARP.
        let mut hr = unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                flags,
                None,
                D3D11_SDK_VERSION,
                Some(&mut d3d_device),
                None,
                None,
            )
        };
        if hr.is_err() {
            // SAFETY: Software WARP fallback when no hardware adapter is available.
            hr = unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_WARP,
                    HMODULE::default(),
                    flags,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut d3d_device),
                    None,
                    None,
                )
            };
        }
        if hr.is_err() {
            return false;
        }
        let Some(d3d) = d3d_device else {
            return false;
        };
        let Ok(dxgi_device) = d3d.cast::<IDXGIDevice>() else {
            return false;
        };
        self.d3d_device = Some(d3d);
        self.dxgi_device = Some(dxgi_device.clone());

        if self.d2d_factory.is_none() {
            let options = D2D1_FACTORY_OPTIONS::default();
            // SAFETY: Device-independent single-threaded D2D1 factory survives device loss.
            let Ok(factory) = (unsafe {
                D2D1CreateFactory::<ID2D1Factory1>(
                    D2D1_FACTORY_TYPE_SINGLE_THREADED,
                    Some(&options),
                )
            }) else {
                return false;
            };
            self.d2d_factory = Some(factory);
        }

        let Some(d2d_factory) = self.d2d_factory.as_ref() else {
            return false;
        };
        // SAFETY: Creating `ID2D1Device` and `ID2D1DeviceContext` bound to `dxgi_device`.
        let Ok(d2d_device) = (unsafe { d2d_factory.CreateDevice(&dxgi_device) }) else {
            return false;
        };
        // SAFETY: `d2d_device` is valid.
        let Ok(d2d_context) =
            (unsafe { d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE) })
        else {
            return false;
        };
        self.d2d_device = Some(d2d_device);
        self.d2d_context = Some(d2d_context);

        if self.dwrite_factory.is_none() {
            let dw_res = unsafe {
                // SAFETY: Creating shared DirectWrite factory (device-independent).
                DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED)
            };
            if let Ok(dw) = dw_res {
                self.dwrite_factory = Some(dw);
            } else {
                return false;
            }
        }
        let _ = self.ensure_wic_factory();
        self.apply_dpi();

        // SAFETY: Querying parent `IDXGIFactory2` from `dxgi_device`'s adapter.
        let Ok(adapter) = (unsafe { dxgi_device.GetAdapter() }) else {
            return false;
        };
        // SAFETY: `adapter` parent is `IDXGIFactory2`.
        let Ok(dxgi_factory) = (unsafe { adapter.GetParent::<IDXGIFactory2>() }) else {
            return false;
        };

        let swap_desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: self.width,
            Height: self.height,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: Default::default(),
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
            Flags: 0,
        };
        // SAFETY: Creating premultiplied DirectComposition swap chain.
        let Ok(swap_chain) =
            (unsafe { dxgi_factory.CreateSwapChainForComposition(&dxgi_device, &swap_desc, None) })
        else {
            return false;
        };

        // SAFETY: Creating DirectComposition device, target (`topmost = FALSE`), and root visual.
        let Ok(dcomp_device) =
            (unsafe { DCompositionCreateDevice::<_, IDCompositionDevice>(&dxgi_device) })
        else {
            return false;
        };
        // Keep the DirectComposition visual *below* native child HWNDs (`topmost = false`).
        // SAFETY: `self.hwnd` is the target shell window.
        let Ok(dcomp_target) = (unsafe { dcomp_device.CreateTargetForHwnd(self.hwnd, false) })
        else {
            return false;
        };
        // SAFETY: Creating root composition visual.
        let Ok(dcomp_visual) = (unsafe { dcomp_device.CreateVisual() }) else {
            return false;
        };
        // SAFETY: Binding `swap_chain` to `dcomp_visual`, setting root, and committing.
        unsafe {
            if dcomp_visual.SetContent(&swap_chain).is_err() {
                return false;
            }
            if dcomp_target.SetRoot(&dcomp_visual).is_err() {
                return false;
            }
            if dcomp_device.Commit().is_err() {
                return false;
            }
        }

        self.dxgi_factory = Some(dxgi_factory);
        self.swap_chain = Some(swap_chain);
        self.dcomp_device = Some(dcomp_device);
        self.dcomp_target = Some(dcomp_target);
        self.dcomp_visual = Some(dcomp_visual);

        self.create_target_bitmap()
    }

    fn configure_text_rendering(&self) {
        let Some(ctx) = self.d2d_context.as_ref() else {
            return;
        };
        // Grayscale AA avoids ClearType RGB alpha fringes on premultiplied DirectComposition over Mica Alt.
        // SAFETY: `ctx` is a valid `ID2D1DeviceContext`.
        unsafe {
            ctx.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        }
        let Some(dw) = self.dwrite_factory.as_ref() else {
            return;
        };
        // SAFETY: Querying monitor gamma and creating custom symmetric flat-pixel rendering params.
        unsafe {
            let monitor_params: Option<IDWriteRenderingParams> =
                if !self.hwnd.0.is_null() && IsWindow(Some(self.hwnd)).as_bool() {
                    let monitor = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTOPRIMARY);
                    if !monitor.0.is_null() {
                        dw.CreateMonitorRenderingParams(monitor).ok()
                    } else {
                        None
                    }
                } else {
                    None
                }
                .or_else(|| dw.CreateRenderingParams().ok());

            let gamma = monitor_params.as_ref().map_or(1.8, |p| p.GetGamma());
            if let Ok(custom) = dw.CreateCustomRenderingParams(
                gamma,
                1.0,
                0.0,
                DWRITE_PIXEL_GEOMETRY_FLAT,
                DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC,
            ) {
                ctx.SetTextRenderingParams(&custom);
            }
        }
    }

    fn create_target_bitmap(&self) -> bool {
        let (Some(swap_chain), Some(ctx)) = (self.swap_chain.as_ref(), self.d2d_context.as_ref())
        else {
            return false;
        };
        // SAFETY: Obtaining back-buffer 0 `IDXGISurface` and wrapping as D2D target bitmap.
        unsafe {
            let Ok(surface) = swap_chain.GetBuffer::<IDXGISurface>(0) else {
                return false;
            };
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: self.dpi_scale * 96.0,
                dpiY: self.dpi_scale * 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                colorContext: std::mem::ManuallyDrop::new(None),
            };
            let Ok(bitmap) = ctx.CreateBitmapFromDxgiSurface(&surface, Some(&props)) else {
                return false;
            };
            ctx.SetTarget(&bitmap);
        }
        true
    }

    /// Resizes the swap chain and rebinds the target bitmap, recovering via full ladder on failure.
    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        // Kept without a swap chain too: the next attempt to create one uses this size.
        self.width = width;
        self.height = height;
        if self.swap_chain.is_none() {
            return;
        }
        if let Some(ctx) = self.d2d_context.as_ref() {
            // SAFETY: Detaching target bitmap before `ResizeBuffers`.
            unsafe {
                ctx.SetTarget(None);
            }
        }
        let hr = if let Some(sc) = self.swap_chain.as_ref() {
            // SAFETY: Resizing swap chain buffers with existing format/flags.
            unsafe {
                sc.ResizeBuffers(
                    0,
                    self.width,
                    self.height,
                    DXGI_FORMAT_UNKNOWN,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )
            }
        } else {
            return;
        };
        if hr.is_err() {
            if !self.recreate_swap_chain_and_target() {
                let _ = self.recreate_device_chain();
            }
            return;
        }
        self.apply_dpi();
        let _ = self.create_target_bitmap();
    }

    fn recreate_swap_chain_and_target(&mut self) -> bool {
        self.width = self.width.max(1);
        self.height = self.height.max(1);

        if let Some(ctx) = self.d2d_context.as_ref() {
            // SAFETY: Detaching stale target bitmap before replacing swap chain.
            unsafe {
                ctx.SetTarget(None);
            }
        }
        let (Some(dxgi_factory), Some(dxgi_device), Some(dcomp_visual), Some(dcomp_device)) = (
            self.dxgi_factory.as_ref(),
            self.dxgi_device.as_ref(),
            self.dcomp_visual.as_ref(),
            self.dcomp_device.as_ref(),
        ) else {
            return false;
        };

        let swap_desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: self.width,
            Height: self.height,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: Default::default(),
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
            Flags: 0,
        };
        // SAFETY: Creating replacement composition swap chain and binding to visual.
        let Ok(new_sc) =
            (unsafe { dxgi_factory.CreateSwapChainForComposition(dxgi_device, &swap_desc, None) })
        else {
            return false;
        };
        self.swap_chain = Some(new_sc.clone());
        // SAFETY: Updating composition visual content and committing.
        unsafe {
            if dcomp_visual.SetContent(&new_sc).is_err() {
                return false;
            }
            if dcomp_device.Commit().is_err() {
                return false;
            }
        }
        if !self.create_target_bitmap() {
            return false;
        }
        self.device_recreated = true;
        true
    }

    fn recreate_device_chain(&mut self) -> bool {
        if !self.create_device_chain() {
            return false;
        }
        self.device_recreated = true;
        true
    }

    /// Queries the current window DPI and updates D2D context DPI + grayscale text rendering params.
    pub fn apply_dpi(&mut self) {
        let mut dpi = 96u32;
        if !self.hwnd.0.is_null() {
            // SAFETY: Validating `self.hwnd` and querying per-monitor DPI.
            unsafe {
                if IsWindow(Some(self.hwnd)).as_bool() {
                    let window_dpi = GetDpiForWindow(self.hwnd);
                    if window_dpi != 0 {
                        dpi = window_dpi;
                    }
                }
            }
        }
        self.dpi_scale = dpi as f32 / 96.0;
        if let Some(ctx) = self.d2d_context.as_ref() {
            let dpi_f = dpi as f32;
            // SAFETY: Updating D2D context DPI on the render thread.
            unsafe {
                ctx.SetDpi(dpi_f, dpi_f);
            }
            self.configure_text_rendering();
        }
    }

    /// `false` after a lost device could not be replaced.
    #[must_use]
    pub const fn has_device(&self) -> bool {
        self.d2d_context.is_some()
    }

    /// Begins a Direct2D frame. Returns `None` if device recreation failed.
    pub fn begin_frame(&mut self) -> Option<&ID2D1DeviceContext> {
        if self.d2d_context.is_none() && !self.recreate_device_chain() {
            return None;
        }
        let ctx = self.d2d_context.as_ref()?;
        // SAFETY: `BeginDraw` pairs with `end_frame()`'s `EndDraw`.
        unsafe {
            ctx.BeginDraw();
        }
        Some(ctx)
    }

    /// Ends the current frame and presents via DXGI, running the device-loss recovery ladder on errors.
    pub fn end_frame(&mut self) {
        let (Some(ctx), Some(sc)) = (self.d2d_context.as_ref(), self.swap_chain.as_ref()) else {
            return;
        };
        // SAFETY: `EndDraw` completes the frame opened by `begin_frame`.
        let end_res = unsafe { ctx.EndDraw(None, None) };
        if let Err(err) = end_res {
            let code = err.code();
            if code.0 == K_D2DERR_RECREATE_TARGET
                || code == DXGI_ERROR_DEVICE_REMOVED
                || code == DXGI_ERROR_DEVICE_RESET
            {
                let _ = self.recreate_device_chain();
                return;
            }
            if !self.recreate_swap_chain_and_target() {
                let _ = self.recreate_device_chain();
            }
            return;
        }
        // SAFETY: Presenting swap chain with vsync interval 1.
        let present_hr = unsafe { sc.Present(1, Default::default()) };
        if present_hr.is_err() && !self.recreate_swap_chain_and_target() {
            let _ = self.recreate_device_chain();
        }
    }

    /// Returns `true` once after device or swap-chain recreation so consumers can
    /// invalidate cached device-dependent bitmaps/brushes.
    pub fn consume_device_recreated(&mut self) -> bool {
        let recreated = self.device_recreated;
        self.device_recreated = false;
        recreated
    }

    #[inline]
    fn ensure_shared_brush_color(&mut self, color: D2D1_COLOR_F) -> bool {
        let color_bits = [
            color.r.to_bits(),
            color.g.to_bits(),
            color.b.to_bits(),
            color.a.to_bits(),
        ];
        if self.shared_brush.is_none() {
            let Some(ctx) = self.d2d_context.as_ref() else {
                return false;
            };
            // SAFETY: Creating the single reusable solid color brush for steady-state rendering.
            let Ok(brush) = (unsafe { ctx.CreateSolidColorBrush(&color, None) }) else {
                return false;
            };
            let base = brush.cast::<ID2D1Brush>().ok();
            self.shared_brush = Some(brush);
            self.shared_brush_base = base;
            self.last_brush_color = Some(color_bits);
            return true;
        }
        if self.last_brush_color != Some(color_bits) {
            if let Some(brush) = self.shared_brush.as_ref() {
                // SAFETY: Updating cached brush color in place.
                unsafe {
                    brush.SetColor(&color);
                }
            }
            self.last_brush_color = Some(color_bits);
        }
        true
    }

    /// Zero-allocation cached solid brush helper; updates color in place only when changed.
    pub fn solid_brush(&mut self, color: D2D1_COLOR_F) -> Option<&ID2D1SolidColorBrush> {
        if !self.ensure_shared_brush_color(color) {
            return None;
        }
        self.shared_brush.as_ref()
    }

    /// Zero-allocation cached base `ID2D1Brush` helper avoiding per-draw COM `QueryInterface`.
    pub fn solid_brush_base(&mut self, color: D2D1_COLOR_F) -> Option<&ID2D1Brush> {
        if !self.ensure_shared_brush_color(color) {
            return None;
        }
        self.shared_brush_base.as_ref()
    }

    /// Returns a lazily created, cached device-independent DirectWrite text format.
    pub fn get_text_format(&mut self, style: TextStyle) -> Option<&IDWriteTextFormat> {
        let idx = style as usize;
        if self.text_formats[idx].is_some() {
            return self.text_formats[idx].as_ref();
        }
        if self.dwrite_factory.is_none() {
            // SAFETY: Lazily creating shared DirectWrite factory.
            self.dwrite_factory =
                unsafe { DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED).ok() };
        }
        let dw = self.dwrite_factory.as_ref()?;

        let (is_icon, size_dip, weight) = match style {
            TextStyle::Caption => (
                false,
                UiMetrics::FONT_SIZE_CAPTION,
                DWRITE_FONT_WEIGHT_REGULAR,
            ),
            TextStyle::Body => (false, UiMetrics::FONT_SIZE_BODY, DWRITE_FONT_WEIGHT_REGULAR),
            TextStyle::BodySemibold => (
                false,
                UiMetrics::FONT_SIZE_BODY,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
            ),
            TextStyle::Subtitle => (
                false,
                UiMetrics::FONT_SIZE_SUBTITLE,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
            ),
            TextStyle::Title => (
                false,
                UiMetrics::FONT_SIZE_TITLE,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
            ),
            TextStyle::Icon10 => (true, 10.0, DWRITE_FONT_WEIGHT_REGULAR),
            TextStyle::Icon12 => (true, 12.0, DWRITE_FONT_WEIGHT_REGULAR),
            TextStyle::Icon14 => (true, 14.0, DWRITE_FONT_WEIGHT_REGULAR),
            TextStyle::Icon16 => (true, 16.0, DWRITE_FONT_WEIGHT_REGULAR),
            TextStyle::Icon20 => (true, 20.0, DWRITE_FONT_WEIGHT_REGULAR),
            TextStyle::Icon24 => (true, 24.0, DWRITE_FONT_WEIGHT_REGULAR),
            TextStyle::Icon40 => (true, 40.0, DWRITE_FONT_WEIGHT_REGULAR),
        };

        let primary = if is_icon {
            resolve_ui_icon_font_family(Some(dw))
        } else {
            resolve_ui_text_font_family(Some(dw))
        };
        let fallback = if is_icon {
            "Segoe MDL2 Assets"
        } else {
            "Segoe UI"
        };

        let locale = HSTRING::from("");
        let primary_h = HSTRING::from(primary);
        // SAFETY: Creating `IDWriteTextFormat` with fallback font family.
        let format = unsafe {
            dw.CreateTextFormat(
                &primary_h,
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size_dip,
                &locale,
            )
            .or_else(|_| {
                let fallback_h = HSTRING::from(fallback);
                dw.CreateTextFormat(
                    &fallback_h,
                    None,
                    weight,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size_dip,
                    &locale,
                )
            })
            .ok()?
        };

        // SAFETY: Configuring single-line wrapping, vertical centering, and ellipsis trimming.
        unsafe {
            let _ = format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
            let _ = format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            if is_icon {
                let _ = format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
            } else if let Ok(ellipsis) = dw.CreateEllipsisTrimmingSign(&format) {
                let trimming = DWRITE_TRIMMING {
                    granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                    delimiter: 0,
                    delimiterCount: 0,
                };
                let _ = format.SetTrimming(&trimming, &ellipsis);
            }
        }

        self.text_formats[idx] = Some(format);
        self.text_formats[idx].as_ref()
    }

    /// Lazily initializes and returns the shared WIC imaging factory (`IWICImagingFactory`).
    pub fn ensure_wic_factory(&mut self) -> Option<&IWICImagingFactory> {
        if self.wic_factory.is_none() {
            // SAFETY: Creating in-proc `CLSID_WICImagingFactory` (`IWICImagingFactory`).
            self.wic_factory = unsafe {
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()
            };
        }
        self.wic_factory.as_ref()
    }

    /// Creates a WIC imaging factory2 instance when needed by D2D/WIC interop callers.
    #[must_use]
    pub fn create_wic_factory2() -> Option<IWICImagingFactory2> {
        // SAFETY: Creating in-proc `CLSID_WICImagingFactory` as `IWICImagingFactory2`.
        unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok() }
    }

    /// Uploads a premultiplied `32bpp BGRA8` pixel buffer into a device-bound `ID2D1Bitmap1`.
    #[must_use]
    pub fn create_bitmap_from_bgra(
        &self,
        width: u32,
        height: u32,
        bgra: &[u8],
    ) -> Option<ID2D1Bitmap1> {
        let ctx = self.d2d_context.as_ref()?;
        let pitch = width.checked_mul(4)?;
        let expected_len = (pitch as usize).checked_mul(height as usize)?;
        if width == 0 || height == 0 || bgra.len() < expected_len {
            return None;
        }
        let size = windows::Win32::Graphics::Direct2D::Common::D2D_SIZE_U { width, height };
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
        // SAFETY: `bgra` has at least `pitch * height` bytes for `CreateBitmap`.
        unsafe {
            ctx.CreateBitmap(size, Some(bgra.as_ptr().cast::<c_void>()), pitch, &props)
                .ok()
        }
    }

    /// Hints DXGI to trim unused GPU memory (called when minimized).
    pub fn trim_memory(&self) {
        let Some(dxgi) = self.dxgi_device.as_ref() else {
            return;
        };
        if let Ok(dxgi3) = dxgi.cast::<IDXGIDevice3>() {
            // SAFETY: `dxgi3` is a valid `IDXGIDevice3`.
            unsafe {
                dxgi3.Trim();
            }
        }
    }

    #[must_use]
    pub const fn dpi_scale(&self) -> f32 {
        self.dpi_scale
    }

    #[must_use]
    pub const fn pixel_width(&self) -> u32 {
        self.width
    }

    #[must_use]
    pub const fn pixel_height(&self) -> u32 {
        self.height
    }

    #[must_use]
    pub fn dip_width(&self) -> f32 {
        if self.dpi_scale > 0.0 {
            self.width as f32 / self.dpi_scale
        } else {
            self.width as f32
        }
    }

    #[must_use]
    pub fn dip_height(&self) -> f32 {
        if self.dpi_scale > 0.0 {
            self.height as f32 / self.dpi_scale
        } else {
            self.height as f32
        }
    }

    pub fn set_mica_active(&mut self, active: bool) {
        self.mica_active = active;
    }

    #[must_use]
    pub const fn mica_active(&self) -> bool {
        self.mica_active
    }

    #[must_use]
    pub fn d2d_factory(&self) -> Option<&ID2D1Factory1> {
        self.d2d_factory.as_ref()
    }

    #[must_use]
    pub fn dwrite_factory(&self) -> Option<&IDWriteFactory> {
        self.dwrite_factory.as_ref()
    }

    #[must_use]
    pub fn wic_factory(&self) -> Option<&IWICImagingFactory> {
        self.wic_factory.as_ref()
    }

    #[must_use]
    pub fn device_context(&self) -> Option<&ID2D1DeviceContext> {
        self.d2d_context.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renderer_defaults_and_font_probing() {
        let mut r = D2DRenderer::new();
        assert!(!r.consume_device_recreated());
        assert!(!r.mica_active());
        r.set_mica_active(true);
        assert!(r.mica_active());
        assert_eq!(r.pixel_width(), 1);
        assert_eq!(r.pixel_height(), 1);
        assert!(!resolve_ui_text_font_family(None).is_empty());
        assert!(!resolve_ui_icon_font_family(None).is_empty());
    }

    #[test]
    fn a_partly_failed_device_chain_leaves_nothing_behind() {
        let mut r = D2DRenderer::new();
        // The device and its context are created first; the composition target then fails,
        // because there is no window.
        assert!(!r.initialize(HWND::default()));
        assert!(r.d2d_factory().is_some(), "the attempt must get that far");
        assert!(r.device_context().is_none());
        assert!(r.begin_frame().is_none());
        // The size of a window resized meanwhile is the one the next attempt uses.
        r.resize(640, 480);
        assert_eq!((r.pixel_width(), r.pixel_height()), (640, 480));
    }
}
