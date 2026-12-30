//! Shared Win32 UTF-16 <-> UTF-8, DPI, accent-color, `WindowProbe`, and shutdown diagnostics helpers.

use std::ffi::{OsStr, OsString, c_void};
use std::os::windows::ffi::{OsStrExt, OsStringExt};

use ff_protocol::diagnostics::{
    DiagnosticCategory, DiagnosticCode, DiagnosticEvent, DiagnosticFormat, append_diagnostic,
};
use ff_ui_core::seams::window_probe::{WindowId, WindowProbe};
use ff_ui_core::ui_theme::{ColorF, adjust_system_accent_color};
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::{
    IsWindow, IsWindowVisible, SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos,
};

/// Encodes a Rust `&str` into a NUL-terminated UTF-16 buffer for Win32 `*W` APIs.
#[must_use]
pub fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Encodes a Rust `&str` into a non-terminated UTF-16 buffer.
#[must_use]
pub fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().collect()
}

/// Converts a UTF-16 slice (not NUL-terminated) to a Rust `String`.
#[must_use]
pub fn from_wide(units: &[u16]) -> String {
    OsString::from_wide(units).to_string_lossy().into_owned()
}

/// Converts a NUL-terminated UTF-16 buffer (stopping at the first NUL) to a Rust `String`.
#[must_use]
pub fn from_wide_null(units: &[u16]) -> String {
    let len = units.iter().position(|&c| c == 0).unwrap_or(units.len());
    from_wide(&units[..len])
}

/// Converts a Win32 `HWND` into an opaque [`WindowId`].
#[must_use]
pub fn hwnd_to_window_id(hwnd: HWND) -> WindowId {
    WindowId(hwnd.0 as usize)
}

/// Converts an opaque [`WindowId`] back into a Win32 `HWND`.
#[must_use]
pub fn window_id_to_hwnd(id: WindowId) -> HWND {
    HWND(id.0 as *mut c_void)
}

/// Live Win32 implementation of [`WindowProbe`] for `ff-ui-core` HWND seams.
#[derive(Debug, Clone, Copy, Default)]
pub struct Win32WindowProbe;

impl WindowProbe for Win32WindowProbe {
    fn is_valid(&self, id: WindowId) -> bool {
        if id.is_null() {
            return false;
        }
        let hwnd = window_id_to_hwnd(id);
        // SAFETY: `IsWindow` safely validates any arbitrary HWND value.
        unsafe { IsWindow(Some(hwnd)).as_bool() }
    }

    fn is_visible(&self, id: WindowId) -> bool {
        if !self.is_valid(id) {
            return false;
        }
        let hwnd = window_id_to_hwnd(id);
        // SAFETY: `hwnd` was just validated by `IsWindow`.
        unsafe { IsWindowVisible(hwnd).as_bool() }
    }

    fn is_enabled(&self, id: WindowId) -> bool {
        if !self.is_valid(id) {
            return false;
        }
        let hwnd = window_id_to_hwnd(id);
        // SAFETY: `hwnd` was just validated by `IsWindow`.
        unsafe { IsWindowEnabled(hwnd).as_bool() }
    }
}

/// Returns the system DPI scale factor (`1.0` at 96 DPI).
#[must_use]
pub fn system_dpi_scale() -> f32 {
    // SAFETY: `GetDpiForSystem` takes no pointers and returns the system DPI.
    let dpi = unsafe { GetDpiForSystem() };
    if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 }
}

/// Moves a window to the bounds Windows suggests with `WM_DPICHANGED`, so that it keeps its
/// apparent size and does not jump back to the monitor it was dragged from.
///
/// # Safety
/// `lparam` must be the one received with `WM_DPICHANGED`.
pub unsafe fn apply_suggested_dpi_bounds(hwnd: HWND, lparam: LPARAM) {
    let suggested = lparam.0 as *const RECT;
    // SAFETY: Per the contract, `suggested` is null or points to the `RECT` of the message.
    if let Some(rc) = unsafe { suggested.as_ref() } {
        // SAFETY: `hwnd` is only passed on; an invalid handle makes the call fail.
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                rc.left,
                rc.top,
                rc.right - rc.left,
                rc.bottom - rc.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

/// Returns the per-window DPI scale factor (`1.0` at 96 DPI), falling back to system DPI.
#[must_use]
pub fn dpi_scale_for_window(hwnd: HWND) -> f32 {
    if !hwnd.0.is_null() {
        // SAFETY: Checking `IsWindow` before querying per-window DPI.
        let valid = unsafe { IsWindow(Some(hwnd)).as_bool() };
        if valid {
            // SAFETY: `hwnd` is a valid window handle.
            let dpi = unsafe { GetDpiForWindow(hwnd) };
            if dpi != 0 {
                return dpi as f32 / 96.0;
            }
        }
    }
    system_dpi_scale()
}

// Direct advapi32 import avoids adding `Win32_System_Registry` to `Cargo.toml`.
#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegGetValueW(
        hkey: isize,
        lp_sub_key: *const u16,
        lp_value: *const u16,
        dw_flags: u32,
        pdw_type: *mut u32,
        pv_data: *mut c_void,
        pcb_data: *mut u32,
    ) -> i32;
}

const HKEY_CURRENT_USER_RAW: isize = -0x7FFF_FFFF_i32 as isize;
const RRF_RT_REG_DWORD: u32 = 0x0000_0010;

/// Queries `HKCU\Software\Microsoft\Windows\DWM\AccentColor` (ABGR DWORD)
/// with contrast-preserving lift/darken, falling back to Fluent 2 defaults.
#[must_use]
pub fn query_system_accent_color(dark: bool) -> ColorF {
    let subkey = to_wide_null(r"Software\Microsoft\Windows\DWM");
    let value_name = to_wide_null("AccentColor");
    let mut abgr: u32 = 0;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;
    // SAFETY: Stack pointers `abgr` and `size` match `RRF_RT_REG_DWORD` (4 bytes),
    // and `subkey`/`value_name` are NUL-terminated UTF-16 strings.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER_RAW,
            subkey.as_ptr(),
            value_name.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&raw mut abgr).cast(),
            &raw mut size,
        )
    };
    let raw = if status == 0 && size == std::mem::size_of::<u32>() as u32 {
        Some(abgr)
    } else {
        None
    };
    adjust_system_accent_color(raw, dark)
}

/// Opt-in metadata-only shutdown diagnostics (`ShutdownDiagnostics.h`).
/// Emits `FFDIAG_UI_SHUTDOWN_PHASE` JSON records only when `FASTFILES_UIA_DIAGNOSTICS=1`.
pub struct ShutdownDiagnostics;

impl ShutdownDiagnostics {
    pub fn append_shutdown_phase(phase: &str, outcome: &str) {
        let Some(val) = std::env::var_os("FASTFILES_UIA_DIAGNOSTICS") else {
            return;
        };
        if val != "1" {
            return;
        }
        let event = DiagnosticEvent {
            category: DiagnosticCategory::UiInteraction,
            code: DiagnosticCode::UiShutdownPhase,
            state: phase.to_owned(),
            outcome: outcome.to_owned(),
            ..Default::default()
        };
        let _ = append_diagnostic(&event, DiagnosticFormat::Json);
    }
}

/// Convenience alias matching C++ `AppendShutdownPhase`.
pub fn append_shutdown_phase(phase: &str, outcome: &str) {
    ShutdownDiagnostics::append_shutdown_phase(phase, outcome);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_round_trips_and_window_probe() {
        let s = r"C:\FastFiles\Тест 🚀";
        let w = to_wide_null(s);
        assert_eq!(w.last().copied(), Some(0));
        assert_eq!(from_wide_null(&w), s);
        assert_eq!(from_wide(&to_wide(s)), s);

        let probe = Win32WindowProbe;
        assert!(!probe.is_valid(WindowId::NULL));
        assert!(!probe.is_visible(WindowId::NULL));
        assert!(!probe.is_enabled(WindowId::NULL));
        assert!(!probe.is_valid(WindowId(0xDEAD_BEEF)));
    }

    #[test]
    fn system_dpi_and_accent_color_are_sane() {
        assert!(system_dpi_scale() >= 1.0);
        let dark = query_system_accent_color(true);
        let light = query_system_accent_color(false);
        assert_eq!(dark.a, 1.0);
        assert_eq!(light.a, 1.0);
    }
}
