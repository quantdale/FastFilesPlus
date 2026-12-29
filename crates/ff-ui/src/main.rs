#![windows_subsystem = "windows"]

//! FastFiles desktop shell (`FastFiles.exe`) entrypoint (`src/ui/src/Main.cpp`).

use ff_protocol::diagnostics::{
    DiagnosticCategory, DiagnosticCode, DiagnosticEvent, DiagnosticFormat, append_diagnostic,
    record_panics,
};
use ff_protocol::settings::workspace_path;
use ff_ui::shell::session_store;
use ff_ui::shell::window_shell::WindowShell;
use ff_ui_win32::guards::OleInitGuard;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
};
use windows::Win32::UI::Controls::{
    ICC_LISTVIEW_CLASSES, ICC_STANDARD_CLASSES, ICC_TAB_CLASSES, INITCOMMONCONTROLSEX,
    InitCommonControlsEx,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GA_ROOT, GetAncestor, GetMessageW, IsDialogMessageW, MB_ICONERROR, MB_OK,
    MSG, MessageBoxW, SW_SHOW, TranslateMessage,
};
use windows::core::{HSTRING, w};

fn parse_startup_path() -> Option<String> {
    std::env::args().skip(1).find(|arg| !arg.starts_with('-'))
}

/// A windowed program that cannot start has no other way to say why.
fn report_startup_failure(code: DiagnosticCode, state: &str, message: &str) {
    let _ = append_diagnostic(
        &DiagnosticEvent::new(DiagnosticCategory::UiInteraction, code, "", "", state, 0, 0),
        DiagnosticFormat::Json,
    );
    // SAFETY: Both strings are NUL-terminated and outlive this modal call.
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(message),
            w!("FastFiles+"),
            MB_OK | MB_ICONERROR,
        );
    }
}

fn main() {
    ff_protocol::user_profile::enable();
    record_panics();

    // Hardening invariant: restrict default DLL search path to System32 first.
    // SAFETY: `SetDefaultDllDirectories` must run before loading any delay-loaded/COM DLLs.
    unsafe {
        let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    }

    // Fail-closed release signature pin check (always bypassed for debug or release-test).
    if !cfg!(debug_assertions)
        && !ff_setup::IS_RELEASE_TEST_BUILD
        && !ff_setup::are_pinned_signatures_configured()
    {
        report_startup_failure(
            DiagnosticCode::AuthenticodePinsUnconfigured,
            "authenticode-pins-unconfigured",
            "This copy of FastFiles+ was built without the signing certificate it must check \
             its own components against, so it cannot start.\n\nInstall a signed release, or \
             build one as described under \u{201c}Building\u{201d} in the README.",
        );
        std::process::exit(1);
    }

    // Enable PerMonitorV2 DPI awareness before initializing any UI or COM surfaces.
    // SAFETY: Process-wide DPI awareness configuration before creating windows.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let icc = INITCOMMONCONTROLSEX {
        dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
        dwICC: ICC_STANDARD_CLASSES | ICC_LISTVIEW_CLASSES | ICC_TAB_CLASSES,
    };
    // SAFETY: `icc` has exact `dwSize` and standard Win32 common-control flags.
    unsafe {
        let _ = InitCommonControlsEx(&icc);
    }

    // Hold OLE STA initialization across the entire lifetime of every WindowShell.
    let _ole_guard = OleInitGuard::new();

    if let Some(path) = workspace_path() {
        session_store::enable(path);
    }
    let startup_path = parse_startup_path();
    let Some(main_hwnd) = WindowShell::create(startup_path.as_deref(), SW_SHOW.0) else {
        report_startup_failure(
            DiagnosticCode::UiStartupFailed,
            "window-creation-failed",
            "FastFiles+ could not open its window. Update your graphics driver or restart \
             Windows, then try again.\n\nDetails are in \
             %LOCALAPPDATA%\\FastFiles\\logs\\diagnostics.log.",
        );
        std::process::exit(1);
    };
    let _ = main_hwnd;

    let mut msg = MSG::default();
    loop {
        // SAFETY: Standard Win32 UI thread message pump (`GetMessageW` returns 0 on `WM_QUIT`, -1 on error).
        let status = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if status.0 <= 0 {
            break;
        }

        // SAFETY: Determining the root owner window of the focused control for accelerator & dialog routing.
        let target_root = unsafe {
            let root = if !msg.hwnd.0.is_null() {
                GetAncestor(msg.hwnd, GA_ROOT)
            } else {
                GetActiveWindow()
            };
            if root.0.is_null() {
                GetActiveWindow()
            } else {
                root
            }
        };

        if WindowShell::handle_message_filter(target_root, &msg) {
            continue;
        }

        // SAFETY: Querying active window on UI thread for modeless dialog routing.
        let active_dlg = unsafe { GetActiveWindow() };
        if !active_dlg.0.is_null()
            && active_dlg != HWND::default()
            && !WindowShell::is_shell_window(active_dlg)
        {
            // SAFETY: Route Tab/Esc/Enter cleanly for modeless dialogs (Settings/Command Palette/Quick Look).
            if unsafe { IsDialogMessageW(active_dlg, &msg).as_bool() } {
                continue;
            }
        }

        // SAFETY: Standard message translation and dispatch.
        unsafe {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }
}
