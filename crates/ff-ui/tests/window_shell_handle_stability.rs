//! Isolated process handle-stability test for `IconCache` and `WindowShell`
//! steady-state `WM_PAINT` and create/close lifecycles.
//!
//! Kept in its own integration test binary so `GetProcessHandleCount` is never
//! polluted by concurrent sibling unit tests opening files, Restart Manager
//! sessions, or worker threads inside the same process.

use ff_ui::features::QuickLookWindow;
use ff_ui::shell::icon_cache::{IconCache, K_FOLDER_ICON_KEY};
use ff_ui::shell::window_shell::WindowShell;
use ff_ui_win32::guards::OleInitGuard;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, SW_HIDE, SW_SHOWNOACTIVATE,
    SendMessageW, ShowWindow, TranslateMessage, WM_KEYDOWN, WM_PAINT,
};

fn current_handle_count() -> u32 {
    let mut count = 0u32;
    // SAFETY: Querying current process handle count into valid stack u32.
    unsafe {
        let _ = GetProcessHandleCount(GetCurrentProcess(), &mut count);
    }
    count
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
        let mut h5 = 0u32;
        for cycle in 0..20 {
            if cycle == 5 {
                h5 = current_handle_count();
            }
            let ic = IconCache::new(HWND::default());
            ic.prefetch(K_FOLDER_ICON_KEY);
            ic.prefetch("txt");
            std::thread::sleep(std::time::Duration::from_millis(5));
            drop(ic);
        }
        let h20 = current_handle_count();
        assert!(
            h20 as i64 - h5 as i64 <= 0,
            "IconCache leaked handles: h5={h5}, h20={h20}"
        );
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
        let h25 = current_handle_count();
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

    // 3) WindowShell create + close across 20 cycles must not leak handles.
    {
        let mut h5 = 0u32;
        for cycle in 0..20 {
            if cycle == 5 {
                h5 = current_handle_count();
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
        let h20 = current_handle_count();
        assert!(
            h20 as i64 - h5 as i64 <= 0,
            "WindowShell create+close leaked handles: h5={h5}, h20={h20}"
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
                h5 = current_handle_count();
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
        std::thread::sleep(std::time::Duration::from_millis(20));
        let h20 = current_handle_count();
        assert!(
            h20 as i64 - h5 as i64 <= 0,
            "QuickLookWindow rapid reopen leaked handles: h5={h5}, h20={h20}"
        );
    }
}
