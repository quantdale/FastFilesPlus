//! Isolated process handle-stability test for `IconCache` and `WindowShell`
//! steady-state `WM_PAINT` and create/close lifecycles.
//!
//! Kept in its own integration test binary so `GetProcessHandleCount` is never
//! polluted by concurrent sibling unit tests opening files, Restart Manager
//! sessions, or worker threads inside the same process.

use std::sync::Arc;
use std::time::{Duration, Instant};

use ff_ui::features::QuickLookWindow;
use ff_ui::shell::icon_cache::{IconCache, IconCacheBudget, K_FOLDER_ICON_KEY};
use ff_ui::shell::thumbnail_cache::{ContentRevision, ThumbnailCache, ThumbnailCacheBudget};
use ff_ui::shell::window_shell::WindowShell;
use ff_ui_win32::guards::{OleInitGuard, OwnedHbitmap};
use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT,
    IDXGIDevice, IDXGIFactory2,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateDIBSection, DIB_RGB_COLORS, InvalidateRect,
};
use windows::Win32::System::Threading::{
    GR_GDIOBJECTS, GR_USEROBJECTS, GetCurrentProcess, GetGuiResources, GetProcessHandleCount,
};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, SW_HIDE, SW_SHOWNOACTIVATE,
    SendMessageW, ShowWindow, TranslateMessage, WM_KEYDOWN, WM_PAINT,
};
use windows::core::Interface;

fn current_handle_count() -> u32 {
    let mut count = 0u32;
    // SAFETY: Querying current process handle count into valid stack u32.
    unsafe {
        let _ = GetProcessHandleCount(GetCurrentProcess(), &mut count);
    }
    count
}

/// Current handle count once it is at most `limit`, or the count still held after a bounded
/// wait. Background workers are not joined on close, so their last handles may take a
/// moment to go; a leak stays.
fn settled_handle_count(limit: u32) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let now = current_handle_count();
        if now <= limit || Instant::now() >= deadline {
            return now;
        }
        std::thread::sleep(Duration::from_millis(20));
        pump_pending_messages();
    }
}

/// Waits until the handle count has stopped moving and returns it.
fn quiet_handle_count() -> u32 {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last = current_handle_count();
    let mut same = 0;
    while same < 10 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
        pump_pending_messages();
        let now = current_handle_count();
        same = if now == last { same + 1 } else { 0 };
        last = now;
    }
    last
}

/// Handles this machine's graphics stack keeps for `cycles` devices that each created one
/// composition swap chain and released everything, with no FastFiles code involved.
///
/// Normally zero. Capture overlays hook swap chain creation, and some (NVIDIA's
/// `nvspcap64.dll`) leave a named mutex and section behind for every device.
fn graphics_stack_leak(cycles: u32) -> u32 {
    let cycle = || {
        let mut device: Option<ID3D11Device> = None;
        // SAFETY: Creates a hardware device into a valid out-pointer.
        let created = unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&raw mut device),
                None,
                None,
            )
        };
        let (Ok(()), Some(device)) = (created, device) else {
            return;
        };
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: 64,
            Height: 64,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
            ..Default::default()
        };
        // SAFETY: Queries interfaces of the device above and creates a swap chain on it.
        unsafe {
            let dxgi: IDXGIDevice = device.cast().expect("dxgi device");
            let factory: IDXGIFactory2 = dxgi
                .GetAdapter()
                .and_then(|a| a.GetParent())
                .expect("dxgi factory");
            drop(factory.CreateSwapChainForComposition(&dxgi, &raw const desc, None));
        }
    };
    (0..5).for_each(|_| cycle());
    let before = quiet_handle_count();
    (0..cycles).for_each(|_| cycle());
    settled_handle_count(before).saturating_sub(before)
}

fn pump_pending_messages() {
    let mut msg = MSG::default();
    for _ in 0..256 {
        // SAFETY: Draining queued thread messages without blocking.
        if !unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() } {
            break;
        }
        // SAFETY: Translating and dispatching queued thread message.
        unsafe {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }
}

#[test]
fn window_shell_steady_state_paint_and_lifecycle_handles() {
    let _ole = OleInitGuard::new();

    // 1) IconCache resolve + drop across 20 cycles must not leak handles.
    {
        let cycle = || {
            let ic = IconCache::new(HWND::default());
            ic.prefetch(K_FOLDER_ICON_KEY);
            ic.prefetch("txt");
            std::thread::sleep(std::time::Duration::from_millis(5));
            drop(ic);
        };
        (0..5).for_each(|_| cycle());
        let h5 = quiet_handle_count();
        (0..15).for_each(|_| cycle());
        let h20 = settled_handle_count(h5);
        if h20 > h5 {
            // The shell sometimes creates a handle once, after the warmup. A leak keeps growing.
            (0..60).for_each(|_| cycle());
            let h80 = settled_handle_count(h20);
            assert!(
                h20 - h5 < 15 && h80 <= h20,
                "IconCache leaked handles: h5={h5}, h20={h20}, h80={h80}"
            );
        }
    }

    // 2) Live WindowShell executing 25 full `WM_PAINT` cycles must not leak handles.
    {
        let hwnd =
            WindowShell::create(Some("Home"), SW_SHOWNOACTIVATE.0).expect("WindowShell::create");
        let mut h5 = 0u32;
        for paint in 0..25 {
            if paint == 5 {
                // Allow one-time async EngineClient/IconCache/WIC/Shell-COM/DXGI startup handles
                // to settle (including converting any just-resolved icons) before measuring
                // steady-state WM_PAINT handle delta (`h25 - h5 <= 0`).
                let mut prev = current_handle_count();
                let mut stable_ticks = 0u32;
                for _ in 0..20 {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    pump_pending_messages();
                    // SAFETY: Converting any newly arrived icon/thumbnail during warmup.
                    unsafe {
                        let _ = InvalidateRect(Some(hwnd), None, false);
                        let _ = SendMessageW(hwnd, WM_PAINT, Some(WPARAM(0)), Some(LPARAM(0)));
                    }
                    pump_pending_messages();
                    let now = current_handle_count();
                    if now == prev {
                        stable_ticks += 1;
                        if stable_ticks >= 3 {
                            break;
                        }
                    } else {
                        stable_ticks = 0;
                    }
                    prev = now;
                }
                h5 = prev;
            }
            // SAFETY: Triggering full `WM_PAINT` (`render_frame`) on live `WindowShell`.
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
                let _ = SendMessageW(hwnd, WM_PAINT, Some(WPARAM(0)), Some(LPARAM(0)));
            }
            pump_pending_messages();
        }
        let mut h25 = current_handle_count();
        if h25 > h5 {
            // Allow any transient background EngineClient reconnect/DXGI fence handle opened
            // mid-loop to close before judging steady-state leak; a genuine per-paint leak
            // (+20 across 20 paints) will never settle back to `h5`.
            for _ in 0..10 {
                std::thread::sleep(std::time::Duration::from_millis(25));
                pump_pending_messages();
                h25 = current_handle_count();
                if h25 <= h5 {
                    break;
                }
            }
        }
        assert!(
            h25 as i64 - h5 as i64 <= 0,
            "Steady-state WM_PAINT leaked handles: h5={h5}, h25={h25}"
        );
        // SAFETY: Destroying test shell window cleanly.
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
            let _ = DestroyWindow(hwnd);
        }
        pump_pending_messages();
        assert!(!WindowShell::is_shell_window(hwnd));
    }

    // 3) WindowShell create + close across 20 cycles must not leak handles beyond what the
    // graphics stack itself keeps for the 15 devices those windows created.
    {
        let stack_leak = graphics_stack_leak(15);
        let mut h5 = 0u32;
        for cycle in 0..20 {
            if cycle == 5 {
                h5 = quiet_handle_count();
            }
            let hwnd = WindowShell::create(Some("Home"), SW_HIDE.0).expect("WindowShell::create");
            assert!(WindowShell::is_shell_window(hwnd));
            pump_pending_messages();
            // SAFETY: Destroying test shell window cleanly.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            pump_pending_messages();
            assert!(!WindowShell::is_shell_window(hwnd));
        }
        let h20 = settled_handle_count(h5 + stack_leak);
        eprintln!("WindowShell create+close: h5={h5}, h20={h20}, graphics stack={stack_leak}");
        assert!(
            h20 <= h5 + stack_leak,
            "WindowShell create+close leaked handles: h5={h5}, h20={h20}, of which the graphics stack accounts for {stack_leak}"
        );
    }

    // 4) QuickLookWindow rapid Escape-close + reopen across 20 cycles must not leak handles
    // or retain sibling/preview buffers (H4/H6).
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let sample = dir.path().join("quicklook_handle_test.txt");
        std::fs::write(&sample, "quick look handle stability payload\n").expect("write sample");
        let sample_str = sample.to_string_lossy().into_owned();

        let mut ql = QuickLookWindow::new();
        let mut h5 = 0u32;
        for cycle in 0..20 {
            if cycle == 5 {
                h5 = quiet_handle_count();
            }
            assert!(ql.show(
                HWND::default(),
                vec![sample_str.clone()],
                0,
                true,
                1024 * 1024,
            ));
            pump_pending_messages();
            let hwnd = ql.hwnd();
            // SAFETY: Triggering Escape close path directly on QuickLook HWND.
            unsafe {
                let _ = SendMessageW(
                    hwnd,
                    WM_KEYDOWN,
                    Some(WPARAM(usize::from(VK_ESCAPE.0))),
                    Some(LPARAM(0)),
                );
            }
            pump_pending_messages();
            assert!(!ql.has_active_controller());
            assert_eq!(ql.retained_sibling_count(), 0);
            assert_eq!(ql.retained_preview_bytes(), 0);
        }
        drop(ql);
        let h20 = settled_handle_count(h5);
        assert!(
            h20 as i64 - h5 as i64 <= 0,
            "QuickLookWindow rapid reopen leaked handles: h5={h5}, h20={h20}"
        );
    }

    // 5) H1-H3: ThumbnailCache & IconCache churn with held conversion across multiple sizes
    // must plateau GDI/USER handles within budget and recover cleanly after teardown.
    {
        let gdi_count = || -> u32 {
            // SAFETY: Querying process GDI handle count.
            unsafe { GetGuiResources(GetCurrentProcess(), GR_GDIOBJECTS) }
        };
        let user_count = || -> u32 {
            // SAFETY: Querying process USER handle count.
            unsafe { GetGuiResources(GetCurrentProcess(), GR_USEROBJECTS) }
        };

        let make_dib = |px: i32| -> OwnedHbitmap {
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: px,
                    biHeight: -px,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            // SAFETY: Creating test 32bpp DIB section owned by `OwnedHbitmap`.
            let raw = unsafe {
                CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &raw mut bits, None, 0)
                    .expect("CreateDIBSection")
            };
            OwnedHbitmap::from_raw(raw).expect("OwnedHbitmap")
        };

        // IconCache: 350 unique extensions with held conversion must plateau within budget.
        let u_base = user_count();
        let ic_budget = IconCacheBudget {
            max_queued: 64,
            max_pending_handles: 32,
            max_converted_bitmaps: 128,
            max_failed_entries: 128,
        };
        let ic = IconCache::with_budget_and_resolver(HWND::default(), ic_budget, None);
        for batch in 0..7 {
            for i in 0..50 {
                ic.prefetch(&format!(".ffstab_{:04}", batch * 50 + i));
            }
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                let m = ic.metrics();
                if m.queued_count == 0 && m.active_count == 0 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let u_peak_delta = user_count() as i64 - u_base as i64;
        let ic_m = ic.metrics();
        assert!(ic_m.peak_pending_count <= ic_budget.max_pending_handles);
        assert!(
            u_peak_delta <= (ic_budget.max_pending_handles as i64) + 16,
            "IconCache USER handle plateau exceeded budget: delta={u_peak_delta}"
        );
        drop(ic);
        let u_after_delta = user_count() as i64 - u_base as i64;
        assert!(
            u_after_delta <= 2,
            "IconCache USER handles did not recover after drop: delta={u_after_delta}"
        );

        // ThumbnailCache: 300 unique keys across 64/128/256px with held conversion.
        let g_base = gdi_count();
        let tc_budget = ThumbnailCacheBudget {
            max_queued: 64,
            max_pending_handles: 32,
            max_pending_bytes: 4 * 1024 * 1024,
            max_converted_bitmaps: 64,
            max_failed_entries: 128,
        };
        let tc = ThumbnailCache::with_budget_and_resolver(
            HWND::default(),
            tc_budget,
            Some(Arc::new(move |_path, px, _rev, _cancel| {
                Some(make_dib(px as i32))
            })),
        );
        for &px in &[64u32, 128, 256] {
            for i in 0..100 {
                tc.prefetch_with_revision(
                    &format!("C:\\stab\\sz_{px}\\f_{i:04}.png"),
                    px,
                    ContentRevision {
                        size_bytes: 100 + i as u64,
                        modified_time: 1,
                        ..Default::default()
                    },
                );
            }
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                let m = tc.metrics();
                if m.queued_count == 0 && m.active_count == 0 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let g_peak_delta = gdi_count() as i64 - g_base as i64;
        let tc_m = tc.metrics();
        assert!(tc_m.peak_pending_count <= tc_budget.max_pending_handles);
        assert!(tc_m.peak_pending_bytes <= tc_budget.max_pending_bytes);
        assert!(
            g_peak_delta <= (tc_budget.max_pending_handles as i64) + 16,
            "ThumbnailCache GDI handle plateau exceeded budget: delta={g_peak_delta}"
        );
        drop(tc);
        let g_after_delta = gdi_count() as i64 - g_base as i64;
        assert!(
            g_after_delta <= 2,
            "ThumbnailCache GDI handles did not recover after drop: delta={g_after_delta}"
        );
        eprintln!(
            "AFTER_H1_HANDLE_STABILITY: icon_user_peak_delta={u_peak_delta} icon_user_after={u_after_delta} thumb_gdi_peak_delta={g_peak_delta} thumb_gdi_after={g_after_delta} thumb_peak_bytes={}",
            tc_m.peak_pending_bytes
        );
    }
}
