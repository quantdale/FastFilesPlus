//! Clipboard, Shell open/reveal, terminal launch, and leaf-name prompt utilities
//! (`QuickActions.*`).

use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ff_protocol::windows_path::{strip_windows_path_prefix, windows_path_equal};
use ff_ui_core::ui_theme::{UiMetrics, get_ui_theme};
use ff_ui_win32::dark_dialog::erase_dialog_background;
use ff_ui_win32::extended_path::strip_extended_length_prefix;
use ff_ui_win32::guards::{GlobalLockGuard, OwnedHbrush, OwnedHfont};
use ff_ui_win32::native_chrome::apply_immersive_dark_title_bar;
use ff_ui_win32::ui_style::{system_high_contrast, to_colorref};
use ff_ui_win32::util::{dpi_scale_for_window, from_wide, to_wide_null};
use windows::Win32::Foundation::{
    COLORREF, CloseHandle, GlobalFree, HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET,
    DEFAULT_PITCH, FW_NORMAL, GetSysColor, HBRUSH, HDC, OUT_DEFAULT_PRECIS, SetBkColor,
    SetTextColor,
};
use windows::Win32::System::Com::{
    CoTaskMemFree, DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, TYMED_HGLOBAL,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GHND, GMEM_MOVEABLE, GlobalAlloc};
use windows::Win32::System::Ole::{OleGetClipboard, ReleaseStgMedium};
use windows::Win32::System::Threading::{
    CREATE_NEW_CONSOLE, CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus, VK_ESCAPE};
use windows::Win32::UI::Shell::{
    DROPFILES, DragQueryFileW, HDROP, SHOpenFolderAndSelectItems, SHParseDisplayName, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BS_DEFPUSHBUTTON, CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, ES_AUTOHSCROLL, GWLP_USERDATA, GetMessageW, GetWindowLongPtrW, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, HMENU, IDC_ARROW, IDCANCEL, IDOK, IsDialogMessageW,
    LoadCursorW, MB_ICONERROR, MB_OK, MSG, MessageBoxW, RegisterClassExW, SW_SHOW, SW_SHOWNORMAL,
    SendMessageW, SetForegroundWindow, SetWindowLongPtrW, ShowWindow, TranslateMessage,
    WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_CREATE, WM_CTLCOLOREDIT, WM_CTLCOLORSTATIC, WM_DESTROY,
    WM_ERASEBKGND, WM_KEYDOWN, WM_NCCREATE, WM_SETFONT, WNDCLASSEXW, WS_CAPTION, WS_CHILD,
    WS_CLIPCHILDREN, WS_EX_DLGMODALFRAME, WS_POPUP, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};
use windows_core::PCWSTR;

use crate::features::file_operations::{path_for_other_programs, win32_form_names_another_object};

const K_EM_SETSEL: u32 = 0x00B1;

#[repr(C)]
#[allow(non_snake_case)]
struct ShellExecuteInfoW {
    cbSize: u32,
    fMask: u32,
    hwnd: HWND,
    lpVerb: PCWSTR,
    lpFile: PCWSTR,
    lpParameters: PCWSTR,
    lpDirectory: PCWSTR,
    nShow: i32,
    hInstApp: HINSTANCE,
    lpIDList: *mut c_void,
    lpClass: PCWSTR,
    hkeyClass: isize,
    dwHotKey: u32,
    hIconOrMonitor: isize,
    hProcess: windows::Win32::Foundation::HANDLE,
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn ShellExecuteExW(pexecinfo: *mut ShellExecuteInfoW) -> i32;
}

const DROPEFFECT_COPY: u32 = 1;
const DROPEFFECT_MOVE: u32 = 2;

static DARK_THEME_ACTIVE: AtomicBool = AtomicBool::new(true);

pub fn set_quick_actions_dark_theme(dark: bool) {
    DARK_THEME_ACTIVE.store(dark, Ordering::Relaxed);
}

/// Terminal process launch specification.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProcessLaunchSpec {
    pub executable: String,
    pub command_line: String,
    pub current_directory: String,
}

/// Facade struct exported as `QuickActions`.
#[derive(Debug, Clone, Copy, Default)]
pub struct QuickActions;

impl QuickActions {
    pub fn try_open_clipboard(owner: HWND) -> bool {
        try_open_clipboard(owner)
    }

    pub fn copy_text_to_clipboard(owner: HWND, text: &str) -> bool {
        copy_text_to_clipboard(owner, text)
    }

    pub fn copy_paths_to_clipboard(owner: HWND, paths: &[String]) -> bool {
        copy_paths_to_clipboard(owner, paths)
    }

    pub fn copy_files_to_clipboard(owner: HWND, paths: &[String], cut: bool) -> bool {
        copy_files_to_clipboard(owner, paths, cut)
    }

    pub fn read_files_from_clipboard(owner: HWND) -> (Vec<String>, bool) {
        read_files_from_clipboard(owner)
    }

    pub fn empty_clipboard_if_unchanged(owner: HWND, expected_sequence: u32) -> bool {
        empty_clipboard_if_unchanged(owner, expected_sequence)
    }

    pub fn read_drop_handle(
        drop_handle: HGLOBAL,
        preferred_effect_handle: HGLOBAL,
    ) -> Option<(Vec<String>, bool)> {
        read_drop_handle(drop_handle, preferred_effect_handle)
    }

    pub fn has_files_on_clipboard(owner: HWND) -> bool {
        has_files_on_clipboard(owner)
    }

    pub fn write_clipboard_performed_drop_effect(effect: u32, expected_sequence: u32) -> bool {
        write_clipboard_performed_drop_effect(effect, expected_sequence)
    }

    #[must_use]
    pub fn can_use_local_cut_clipboard_fallback(
        clipboard_paths: &[String],
        local_paths: &[String],
        external_cut: bool,
        local_cut: bool,
        current_seq: u32,
        local_seq: u32,
    ) -> bool {
        can_use_local_cut_clipboard_fallback(
            clipboard_paths,
            local_paths,
            external_cut,
            local_cut,
            current_seq,
            local_seq,
        )
    }

    pub fn open_with_default_application(owner: HWND, path: &str) -> bool {
        open_with_default_application(owner, path)
    }

    pub fn show_open_with_picker(owner: HWND, path: &str) -> bool {
        show_open_with_picker(owner, path)
    }

    pub fn reveal_in_explorer(owner: HWND, path: &str) -> bool {
        reveal_in_explorer(owner, path)
    }

    #[must_use]
    pub fn build_windows_terminal_command_line(target_directory: &str) -> String {
        build_windows_terminal_command_line(target_directory)
    }

    pub fn launch_terminal_here(
        owner: HWND,
        target_directory: &str,
        preferred_terminal: &str,
    ) -> bool {
        launch_terminal_here(owner, target_directory, preferred_terminal)
    }

    pub fn prompt_for_leaf_name(owner: HWND, title: &str, initial_value: &str) -> Option<String> {
        prompt_for_leaf_name(owner, title, initial_value)
    }
}

struct ClipboardCloser;

impl Drop for ClipboardCloser {
    fn drop(&mut self) {
        // SAFETY: Paired with a successful `OpenClipboard` on the same thread.
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

/// Retries `OpenClipboard` up to 5 times at 10 ms intervals to ride out transient
/// clipboard manager contention.
pub fn try_open_clipboard(owner: HWND) -> bool {
    let target = if owner.0.is_null() { None } else { Some(owner) };
    for _ in 0..5 {
        // SAFETY: `target` is either null or a valid window handle.
        if unsafe { OpenClipboard(target).is_ok() } {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    false
}

/// Copies UTF-16 text to the Windows clipboard (`CF_UNICODETEXT`).
pub fn copy_text_to_clipboard(owner: HWND, text: &str) -> bool {
    if !try_open_clipboard(owner) {
        return false;
    }
    let _closer = ClipboardCloser;
    // SAFETY: Clipboard is open on the calling thread; allocating `CF_UNICODETEXT`.
    unsafe {
        if EmptyClipboard().is_err() {
            return false;
        }
        let wide = to_wide_null(text);
        let byte_len = wide.len() * std::mem::size_of::<u16>();
        let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, byte_len) else {
            return false;
        };
        {
            let Some(mut lock) = GlobalLockGuard::lock(mem) else {
                let _ = GlobalFree(Some(mem));
                return false;
            };
            std::ptr::copy_nonoverlapping(
                wide.as_ptr().cast::<u8>(),
                lock.as_mut_ptr().cast::<u8>(),
                byte_len,
            );
        }
        if SetClipboardData(13, Some(windows::Win32::Foundation::HANDLE(mem.0))).is_err() {
            let _ = GlobalFree(Some(mem));
            return false;
        }
    }
    true
}

/// Copies CRLF-joined file paths as Unicode text.
pub fn copy_paths_to_clipboard(owner: HWND, paths: &[String]) -> bool {
    if paths.is_empty() {
        return false;
    }
    let joined = paths.join("\r\n");
    copy_text_to_clipboard(owner, &joined)
}

/// Publishes `CF_HDROP` + `Preferred DropEffect` (`DROPEFFECT_COPY` or `DROPEFFECT_MOVE`).
pub fn copy_files_to_clipboard(owner: HWND, paths: &[String], cut: bool) -> bool {
    if paths.is_empty() {
        return false;
    }
    let mut wide_paths: Vec<Vec<u16>> = Vec::with_capacity(paths.len());
    let mut total_units = 1usize; // double-NUL terminator
    for p in paths {
        if p.is_empty() {
            return false;
        }
        let w = to_wide_null(&path_for_other_programs(p));
        let Some(next) = total_units.checked_add(w.len()) else {
            return false;
        };
        total_units = next;
        wide_paths.push(w);
    }
    let header_bytes = std::mem::size_of::<DROPFILES>();
    let Some(payload_bytes) = total_units.checked_mul(std::mem::size_of::<u16>()) else {
        return false;
    };
    let Some(total_bytes) = header_bytes.checked_add(payload_bytes) else {
        return false;
    };

    if !try_open_clipboard(owner) {
        return false;
    }
    let _closer = ClipboardCloser;

    // SAFETY: Clipboard is open on the current thread; allocating `CF_HDROP` and `Preferred DropEffect`.
    unsafe {
        if EmptyClipboard().is_err() {
            return false;
        }
        let Ok(mem) = GlobalAlloc(GHND, total_bytes) else {
            return false;
        };
        {
            let Some(mut lock) = GlobalLockGuard::lock(mem) else {
                let _ = GlobalFree(Some(mem));
                return false;
            };
            let drop_ptr = lock.as_mut_ptr().cast::<DROPFILES>();
            (*drop_ptr).pFiles = header_bytes as u32;
            (*drop_ptr).fWide = true.into();
            let mut dst = lock
                .as_mut_ptr()
                .cast::<u8>()
                .add(header_bytes)
                .cast::<u16>();
            for w in &wide_paths {
                std::ptr::copy_nonoverlapping(w.as_ptr(), dst, w.len());
                dst = dst.add(w.len());
            }
            *dst = 0;
        }
        // CF_HDROP = 15
        if SetClipboardData(15, Some(windows::Win32::Foundation::HANDLE(mem.0))).is_err() {
            let _ = GlobalFree(Some(mem));
            return false;
        }

        let fmt_name = to_wide_null("Preferred DropEffect");
        let effect_fmt = RegisterClipboardFormatW(PCWSTR(fmt_name.as_ptr()));
        if effect_fmt != 0
            && let Ok(eff_mem) = GlobalAlloc(GHND, std::mem::size_of::<u32>())
        {
            let placed = {
                if let Some(mut lock) = GlobalLockGuard::lock(eff_mem) {
                    *lock.as_mut_ptr().cast::<u32>() = if cut {
                        DROPEFFECT_MOVE
                    } else {
                        DROPEFFECT_COPY
                    };
                    true
                } else {
                    false
                }
            };
            if placed {
                if SetClipboardData(
                    effect_fmt,
                    Some(windows::Win32::Foundation::HANDLE(eff_mem.0)),
                )
                .is_err()
                {
                    let _ = GlobalFree(Some(eff_mem));
                }
            } else {
                let _ = GlobalFree(Some(eff_mem));
            }
        }
    }
    true
}

/// Reads `CF_HDROP` and optional `Preferred DropEffect` handles using RAII `GlobalLockGuard`.
#[must_use]
pub fn read_drop_handle(
    drop_handle: HGLOBAL,
    preferred_effect_handle: HGLOBAL,
) -> Option<(Vec<String>, bool)> {
    let drop_lock = GlobalLockGuard::lock(drop_handle)?;
    let hdrop = HDROP(drop_lock.as_ptr().cast_mut());
    // SAFETY: `hdrop` points to locked `CF_HDROP` memory valid for `drop_lock`'s scope.
    let count = unsafe { DragQueryFileW(hdrop, 0xFFFF_FFFF, None) };
    let mut paths = Vec::with_capacity(count as usize);
    for idx in 0..count {
        // SAFETY: Querying required character length for file index `idx`.
        let len = unsafe { DragQueryFileW(hdrop, idx, None) };
        if len == 0 {
            continue;
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        // SAFETY: `buf` has space for `len + 1` UTF-16 code units.
        let written = unsafe { DragQueryFileW(hdrop, idx, Some(&mut buf)) };
        if written > 0 {
            paths.push(strip_extended_length_prefix(&from_wide(
                &buf[..written as usize],
            )));
        }
    }
    let mut cut = false;
    if let Some(effect_lock) = GlobalLockGuard::lock(preferred_effect_handle)
        && effect_lock.len() >= std::mem::size_of::<u32>()
    {
        // SAFETY: `effect_lock` is locked and at least 4 bytes wide.
        let val = unsafe { *effect_lock.as_ptr().cast::<u32>() };
        cut = (val & DROPEFFECT_MOVE) != 0;
    }
    Some((paths, cut))
}

/// Empties the clipboard unless something was copied since `expected_sequence`.
pub fn empty_clipboard_if_unchanged(owner: HWND, expected_sequence: u32) -> bool {
    if !try_open_clipboard(owner) {
        return false;
    }
    let _closer = ClipboardCloser;
    // SAFETY: The clipboard is open on this thread, so its contents cannot change in between.
    unsafe { GetClipboardSequenceNumber() == expected_sequence && EmptyClipboard().is_ok() }
}

/// Reads clipboard files and cut/move flag (`(paths, is_cut)`).
#[must_use]
pub fn read_files_from_clipboard(owner: HWND) -> (Vec<String>, bool) {
    if !try_open_clipboard(owner) {
        return (Vec::new(), false);
    }
    let _closer = ClipboardCloser;
    // SAFETY: Clipboard is open on the current thread; handles are locked before reading.
    unsafe {
        let Ok(drop_h) = GetClipboardData(15) else {
            return (Vec::new(), false);
        };
        let fmt_name = to_wide_null("Preferred DropEffect");
        let eff_fmt = RegisterClipboardFormatW(PCWSTR(fmt_name.as_ptr()));
        let eff_h = if eff_fmt != 0 {
            GetClipboardData(eff_fmt)
                .map(|h| HGLOBAL(h.0))
                .unwrap_or_default()
        } else {
            HGLOBAL::default()
        };
        read_drop_handle(HGLOBAL(drop_h.0), eff_h).unwrap_or_default()
    }
}

/// Returns `true` if `CF_HDROP` is currently present on the clipboard.
/// Uses a `GetClipboardSequenceNumber()` cache and lock-free `IsClipboardFormatAvailable(15)`
/// so steady-state UI frames never call `OpenClipboard` or sleep on clipboard contention.
#[must_use]
pub fn has_files_on_clipboard(_owner: HWND) -> bool {
    // Bit layout: bits 0..32 = sequence number, bit 32 = cache valid, bit 33 = has CF_HDROP.
    static CLIPBOARD_FILES_CACHE: AtomicU64 = AtomicU64::new(0);
    // SAFETY: `GetClipboardSequenceNumber` is a lock-free Win32 query.
    let seq = unsafe { GetClipboardSequenceNumber() };
    if seq != 0 {
        let cached = CLIPBOARD_FILES_CACHE.load(Ordering::Acquire);
        if (cached & (1u64 << 32)) != 0 && (cached as u32) == seq {
            return (cached & (1u64 << 33)) != 0;
        }
    }
    // SAFETY: `IsClipboardFormatAvailable(CF_HDROP=15)` is lock-free and never opens the clipboard.
    let has = unsafe { IsClipboardFormatAvailable(15).is_ok() };
    if seq != 0 {
        let packed = u64::from(seq) | (1u64 << 32) | (u64::from(has) << 33);
        CLIPBOARD_FILES_CACHE.store(packed, Ordering::Release);
    }
    has
}

/// Writes `CFSTR_PERFORMEDDROPEFFECT` onto the current OLE clipboard object when sequence matches.
pub fn write_clipboard_performed_drop_effect(effect: u32, expected_sequence_number: u32) -> bool {
    // SAFETY: Reading clipboard sequence number and querying OLE clipboard `IDataObject`.
    unsafe {
        if expected_sequence_number != 0 && GetClipboardSequenceNumber() != expected_sequence_number
        {
            return false;
        }
        let Ok(data_obj): Result<IDataObject, _> = OleGetClipboard() else {
            return false;
        };
        let fmt_name = to_wide_null("Performed DropEffect");
        let fmt_id = RegisterClipboardFormatW(PCWSTR(fmt_name.as_ptr()));
        if fmt_id == 0 {
            return false;
        }
        let Ok(mem) = GlobalAlloc(GHND, std::mem::size_of::<u32>()) else {
            return false;
        };
        {
            let Some(mut lock) = GlobalLockGuard::lock(mem) else {
                let _ = GlobalFree(Some(mem));
                return false;
            };
            *lock.as_mut_ptr().cast::<u32>() = effect;
        }
        let format = FORMATETC {
            cfFormat: fmt_id as u16,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        let mut medium = STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: windows::Win32::System::Com::STGMEDIUM_0 { hGlobal: mem },
            pUnkForRelease: std::mem::ManuallyDrop::new(None),
        };
        if data_obj.SetData(&format, &medium, true).is_ok() {
            true
        } else {
            ReleaseStgMedium(&raw mut medium);
            false
        }
    }
}

/// Recovers local cut intent when a clipboard manager strips `Preferred DropEffect`
/// while preserving `CF_HDROP` and sequence number.
#[must_use]
pub fn can_use_local_cut_clipboard_fallback(
    clipboard_paths: &[String],
    local_paths: &[String],
    external_cut: bool,
    local_cut: bool,
    current_sequence_number: u32,
    local_sequence_number: u32,
) -> bool {
    if external_cut
        || !local_cut
        || current_sequence_number == 0
        || current_sequence_number != local_sequence_number
        || clipboard_paths.len() != local_paths.len()
    {
        return false;
    }
    clipboard_paths
        .iter()
        .zip(local_paths.iter())
        .all(|(a, b)| windows_path_equal(a, b))
}

/// Computes paths relative to `base`, returning absolute fallback flag if any path diverges.
#[must_use]
pub fn paths_relative_to(paths: &[String], base: &str) -> (Vec<String>, bool) {
    let base_norm = strip_extended_length_prefix(base);
    let base_trimmed = base_norm.trim_end_matches(['\\', '/']);
    let mut used_fallback = false;
    let mut result = Vec::with_capacity(paths.len());

    for raw in paths {
        let clean = strip_extended_length_prefix(raw);
        let p_obj = Path::new(&clean);
        let b_obj = Path::new(base_trimmed);
        // Case-insensitive prefix check on Windows before strip_prefix.
        if let Some(rel) = strip_windows_path_prefix(&clean, base_trimmed)
            .and_then(|rest| rest.strip_prefix(['\\', '/']))
        {
            result.push(rel.to_owned());
        } else if let Ok(rel) = p_obj.strip_prefix(b_obj) {
            result.push(rel.to_string_lossy().into_owned());
        } else {
            used_fallback = true;
            result.push(raw.clone());
        }
    }
    (result, used_fallback)
}

/// Tells the user why `path` is not handed to Windows when Windows would use another object
/// (`note.txt` for `note.txt.`). Returns `true` when it was refused.
pub(crate) fn refuse_name_windows_would_change(owner: HWND, path: &str) -> bool {
    if !win32_form_names_another_object(path) {
        return false;
    }
    let msg = to_wide_null(&format!(
        "Windows cannot find this item by its name, because a name in its path ends in a period or space, or is reserved. Rename it first.\n\n{path}"
    ));
    let cap = to_wide_null("FastFiles+");
    // SAFETY: Displaying error message box owned by `owner`; both strings are NUL-terminated.
    unsafe {
        let _ = MessageBoxW(
            Some(owner),
            PCWSTR(msg.as_ptr()),
            PCWSTR(cap.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
    true
}

/// Opens `path` with the default registered Windows handler (`ShellExecuteW("open")`).
pub fn open_with_default_application(owner: HWND, path: &str) -> bool {
    if refuse_name_windows_would_change(owner, path) {
        return false;
    }
    let verb = to_wide_null("open");
    let file = to_wide_null(&strip_extended_length_prefix(path));
    // SAFETY: Invoking `ShellExecuteW` with NUL-terminated UTF-16 verb and path.
    let res = unsafe {
        ShellExecuteW(
            Some(owner),
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    (res.0 as isize) > 32
}

/// Displays the Windows "Open with..." picker (`ShellExecuteExW("openas")`).
pub fn show_open_with_picker(owner: HWND, path: &str) -> bool {
    if refuse_name_windows_would_change(owner, path) {
        return false;
    }
    let verb = to_wide_null("openas");
    let file = to_wide_null(&strip_extended_length_prefix(path));
    let mut sei = ShellExecuteInfoW {
        cbSize: std::mem::size_of::<ShellExecuteInfoW>() as u32,
        fMask: 0,
        hwnd: owner,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR::null(),
        lpDirectory: PCWSTR::null(),
        nShow: SW_SHOWNORMAL.0,
        hInstApp: HINSTANCE::default(),
        lpIDList: std::ptr::null_mut(),
        lpClass: PCWSTR::null(),
        hkeyClass: 0,
        dwHotKey: 0,
        hIconOrMonitor: 0,
        hProcess: windows::Win32::Foundation::HANDLE::default(),
    };
    // SAFETY: `sei` is valid stack storage with NUL-terminated UTF-16 pointers alive during `ShellExecuteExW`.
    unsafe { ShellExecuteExW(&raw mut sei) != 0 }
}

/// Highlights `path` inside Windows File Explorer (`SHOpenFolderAndSelectItems`).
pub fn reveal_in_explorer(owner: HWND, path: &str) -> bool {
    if path.is_empty() || refuse_name_windows_would_change(owner, path) {
        return false;
    }
    let clean = strip_extended_length_prefix(path);
    let clean_w = to_wide_null(&clean);
    let mut pidl = std::ptr::null_mut();
    // SAFETY: Parsing display name to PIDL, selecting in Explorer, and freeing PIDL via `CoTaskMemFree`.
    let parsed_ok = unsafe {
        SHParseDisplayName(PCWSTR(clean_w.as_ptr()), None, &raw mut pidl, 0, None).is_ok()
            && !pidl.is_null()
    };
    if parsed_ok {
        // SAFETY: `pidl` is a valid absolute PIDL owned by this scope.
        let hr = unsafe { SHOpenFolderAndSelectItems(pidl, None, 0) };
        // SAFETY: Freeing PIDL allocated by `SHParseDisplayName`.
        unsafe {
            CoTaskMemFree(Some(pidl.cast::<c_void>()));
        }
        if hr.is_ok() {
            return true;
        }
    }

    let verb = to_wide_null("open");
    let exe = to_wide_null("explorer.exe");
    let args = to_wide_null(&format!("/select,\"{clean}\""));
    // SAFETY: Fallback `explorer.exe /select,"..."`.
    let res = unsafe {
        ShellExecuteW(
            Some(owner),
            PCWSTR(verb.as_ptr()),
            PCWSTR(exe.as_ptr()),
            PCWSTR(args.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    (res.0 as isize) > 32
}

/// Builds the Windows Terminal command line, doubling trailing backslashes so
/// drive roots like `C:\` become `wt.exe -d "C:\\"`.
#[must_use]
pub fn build_windows_terminal_command_line(target_directory: &str) -> String {
    let mut wt_dir = target_directory.to_owned();
    while wt_dir.len() > 3 && wt_dir.ends_with('\\') {
        wt_dir.pop();
    }
    if wt_dir.is_empty() {
        return "wt.exe".to_owned();
    }
    let trailing = wt_dir.chars().rev().take_while(|&c| c == '\\').count();
    let extra = "\\".repeat(trailing);
    format!("wt.exe -d \"{wt_dir}{extra}\"")
}

/// Launches a terminal emulator in `target_directory` honoring `preferred_terminal`.
pub fn launch_terminal_here(owner: HWND, target_directory: &str, preferred_terminal: &str) -> bool {
    let dir_w = (!target_directory.is_empty()).then(|| to_wide_null(target_directory));
    let dir_ptr = dir_w
        .as_ref()
        .map_or(PCWSTR::null(), |w| PCWSTR(w.as_ptr()));

    let try_launch = |cmd_line: &str,
                      flags: windows::Win32::System::Threading::PROCESS_CREATION_FLAGS|
     -> bool {
        let mut buf = to_wide_null(cmd_line);
        let si = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            ..Default::default()
        };
        let mut pi = PROCESS_INFORMATION::default();
        // SAFETY: `buf` is a mutable NUL-terminated UTF-16 command line; handles closed on success.
        let ok = unsafe {
            CreateProcessW(
                PCWSTR::null(),
                Some(windows_core::PWSTR(buf.as_mut_ptr())),
                None,
                None,
                false,
                flags,
                None,
                dir_ptr,
                &si,
                &raw mut pi,
            )
            .is_ok()
        };
        if ok {
            // SAFETY: Closing spawned thread and process handles.
            unsafe {
                let _ = CloseHandle(pi.hThread);
                let _ = CloseHandle(pi.hProcess);
            }
        }
        ok
    };

    let pref = preferred_terminal.trim();
    let pref_auto = pref.is_empty() || pref.eq_ignore_ascii_case("Auto");
    let pref_ps = pref.eq_ignore_ascii_case("PowerShell");

    if (pref_auto
        || pref.eq_ignore_ascii_case("Windows Terminal")
        || pref.eq_ignore_ascii_case("wt.exe"))
        && try_launch(
            &build_windows_terminal_command_line(target_directory),
            Default::default(),
        )
    {
        return true;
    }
    if (pref_auto
        || pref_ps
        || pref.eq_ignore_ascii_case("PowerShell 7")
        || pref.eq_ignore_ascii_case("pwsh.exe"))
        && try_launch("pwsh.exe", CREATE_NEW_CONSOLE)
    {
        return true;
    }
    if (pref_auto
        || pref_ps
        || pref.eq_ignore_ascii_case("Windows PowerShell")
        || pref.eq_ignore_ascii_case("powershell.exe"))
        && try_launch("powershell.exe", CREATE_NEW_CONSOLE)
    {
        return true;
    }
    if try_launch("cmd.exe", CREATE_NEW_CONSOLE) {
        return true;
    }

    let msg = to_wide_null(
        "No terminal emulator (Windows Terminal, PowerShell, or Command Prompt) could be launched.",
    );
    let cap = to_wide_null("Open terminal");
    // SAFETY: Displaying error message box owned by `owner`.
    unsafe {
        let _ = MessageBoxW(
            Some(owner),
            PCWSTR(msg.as_ptr()),
            PCWSTR(cap.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
    false
}

struct NamePromptState {
    edit: HWND,
    initial_value: String,
    result: Option<String>,
    done: bool,
    scale: f32,
    theme_brush: Option<OwnedHbrush>,
    edit_brush: Option<OwnedHbrush>,
    body_font: Option<OwnedHfont>,
}

unsafe extern "system" fn name_prompt_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: `NamePromptState` lives on `prompt_for_leaf_name`'s stack until modal loop exits.
    unsafe {
        let mut state_ptr = GetWindowLongPtrW(window, GWLP_USERDATA) as *mut NamePromptState;
        if message == WM_NCCREATE && lparam.0 != 0 {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            state_ptr = cs.lpCreateParams.cast::<NamePromptState>();
            SetWindowLongPtrW(window, GWLP_USERDATA, state_ptr as isize);
        }
        let Some(state) = state_ptr.as_mut() else {
            return DefWindowProcW(window, message, wparam, lparam);
        };
        let sc = |dip: f32| -> i32 { (dip * state.scale + 0.5) as i32 };

        match message {
            WM_CREATE => {
                let st_cls = to_wide_null("STATIC");
                let lbl_txt = to_wide_null("Name:");
                let name_static = CreateWindowExW(
                    Default::default(),
                    PCWSTR(st_cls.as_ptr()),
                    PCWSTR(lbl_txt.as_ptr()),
                    WS_CHILD | WS_VISIBLE,
                    sc(12.0),
                    sc(14.0),
                    sc(60.0),
                    sc(22.0),
                    Some(window),
                    None,
                    None,
                    None,
                )
                .unwrap_or_default();

                let ed_cls = to_wide_null("EDIT");
                let init_w = to_wide_null(&state.initial_value);
                state.edit = CreateWindowExW(
                    Default::default(),
                    PCWSTR(ed_cls.as_ptr()),
                    PCWSTR(init_w.as_ptr()),
                    WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                    sc(72.0),
                    sc(10.0),
                    sc(310.0),
                    sc(25.0),
                    Some(window),
                    Some(HMENU(100 as *mut c_void)),
                    None,
                    None,
                )
                .unwrap_or_default();

                let btn_cls = to_wide_null("BUTTON");
                let ok_txt = to_wide_null("OK");
                let ok_btn = CreateWindowExW(
                    Default::default(),
                    PCWSTR(btn_cls.as_ptr()),
                    PCWSTR(ok_txt.as_ptr()),
                    WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
                    sc(220.0),
                    sc(50.0),
                    sc(75.0),
                    sc(26.0),
                    Some(window),
                    Some(HMENU(IDOK.0 as isize as *mut c_void)),
                    None,
                    None,
                )
                .unwrap_or_default();

                let cancel_txt = to_wide_null("Cancel");
                let cancel_btn = CreateWindowExW(
                    Default::default(),
                    PCWSTR(btn_cls.as_ptr()),
                    PCWSTR(cancel_txt.as_ptr()),
                    WS_CHILD | WS_VISIBLE | WS_TABSTOP,
                    sc(307.0),
                    sc(50.0),
                    sc(75.0),
                    sc(26.0),
                    Some(window),
                    Some(HMENU(IDCANCEL.0 as isize as *mut c_void)),
                    None,
                    None,
                )
                .unwrap_or_default();

                if let Some(f) = state.body_font.as_ref() {
                    let fw = WPARAM(f.as_raw().0 as usize);
                    for ctl in [name_static, state.edit, ok_btn, cancel_btn] {
                        let _ = SendMessageW(ctl, WM_SETFONT, Some(fw), Some(LPARAM(1)));
                    }
                }
                let _ = SendMessageW(state.edit, K_EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
                let _ = SetFocus(Some(state.edit));
                LRESULT(0)
            }
            WM_COMMAND => {
                let id = wparam.0 & 0xFFFF;
                if id == IDOK.0 as usize {
                    let len = GetWindowTextLengthW(state.edit);
                    if len > 0 {
                        let mut buf = vec![0u16; (len as usize) + 1];
                        let copied = GetWindowTextW(state.edit, &mut buf);
                        state.result = Some(from_wide(&buf[..copied as usize]));
                    } else {
                        state.result = Some(String::new());
                    }
                    let _ = DestroyWindow(window);
                    return LRESULT(0);
                }
                if id == IDCANCEL.0 as usize {
                    let _ = DestroyWindow(window);
                    return LRESULT(0);
                }
                DefWindowProcW(window, message, wparam, lparam)
            }
            WM_CLOSE => {
                let _ = DestroyWindow(window);
                LRESULT(0)
            }
            WM_ERASEBKGND if state.theme_brush.is_some() => {
                let brush = state.theme_brush.as_ref().map(OwnedHbrush::as_raw);
                erase_dialog_background(window, wparam, brush.unwrap_or_default())
            }
            WM_CTLCOLORSTATIC => {
                let dc = HDC(wparam.0 as *mut c_void);
                let hc = system_high_contrast();
                let theme = get_ui_theme(DARK_THEME_ACTIVE.load(Ordering::Relaxed));
                SetTextColor(
                    dc,
                    if hc {
                        COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOWTEXT))
                    } else {
                        to_colorref(theme.text)
                    },
                );
                SetBkColor(
                    dc,
                    if hc {
                        COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOW))
                    } else {
                        to_colorref(theme.background)
                    },
                );
                state
                    .theme_brush
                    .as_ref()
                    .map_or(LRESULT(0), |b| LRESULT(b.as_raw().0 as isize))
            }
            WM_CTLCOLOREDIT => {
                let dc = HDC(wparam.0 as *mut c_void);
                let hc = system_high_contrast();
                let theme = get_ui_theme(DARK_THEME_ACTIVE.load(Ordering::Relaxed));
                SetTextColor(
                    dc,
                    if hc {
                        COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOWTEXT))
                    } else {
                        to_colorref(theme.search_text)
                    },
                );
                SetBkColor(
                    dc,
                    if hc {
                        COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOW))
                    } else {
                        to_colorref(theme.surface_elevated)
                    },
                );
                state
                    .edit_brush
                    .as_ref()
                    .or(state.theme_brush.as_ref())
                    .map_or(LRESULT(0), |b| LRESULT(b.as_raw().0 as isize))
            }
            WM_DESTROY => {
                state.done = true;
                LRESULT(0)
            }
            _ => DefWindowProcW(window, message, wparam, lparam),
        }
    }
}

/// Shows a themed single-line prompt dialog (`410x120 DIP`) for entering a file or folder name.
pub fn prompt_for_leaf_name(owner: HWND, title: &str, initial_value: &str) -> Option<String> {
    let class_name = to_wide_null("FastFilesNamePrompt");
    // SAFETY: Registering the name-prompt window class once.
    let instance: HINSTANCE = unsafe { GetModuleHandleW(None).unwrap_or_default().into() };
    // SAFETY: Loading standard arrow cursor from system resources.
    let arrow_cursor = unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() };
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(name_prompt_proc),
        hInstance: instance,
        hCursor: arrow_cursor,
        hbrBackground: HBRUSH(
            ((windows::Win32::Graphics::Gdi::COLOR_WINDOW.0 + 1) as isize) as *mut c_void,
        ),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    // SAFETY: Class name and wndproc remain valid for process lifetime.
    unsafe {
        let _ = RegisterClassExW(&wc);
    }

    let dark = DARK_THEME_ACTIVE.load(Ordering::Relaxed);
    let hc = system_high_contrast();
    let theme = get_ui_theme(dark);
    let scale = dpi_scale_for_window(owner);
    let sc = |dip: f32| -> i32 { (dip * scale + 0.5) as i32 };
    let segoe = to_wide_null("Segoe UI");

    // SAFETY: Creating themed GDI brushes and DPI-scaled font for the prompt dialog.
    let (bg_col, edit_col) = unsafe {
        if hc {
            (
                COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOW)),
                COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOW)),
            )
        } else {
            (
                to_colorref(theme.background),
                to_colorref(theme.surface_elevated),
            )
        }
    };
    // SAFETY: Creating themed GDI brushes for dialog and edit control.
    let theme_brush = OwnedHbrush::from_raw(unsafe { CreateSolidBrush(bg_col) });
    // SAFETY: Creating themed GDI edit background brush.
    let edit_brush = OwnedHbrush::from_raw(unsafe { CreateSolidBrush(edit_col) });
    // SAFETY: Creating DPI-scaled dialog font.
    let body_font = OwnedHfont::from_raw(unsafe {
        CreateFontW(
            -sc(UiMetrics::FONT_SIZE_BODY),
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            u32::from(DEFAULT_PITCH.0),
            PCWSTR(segoe.as_ptr()),
        )
    });
    let mut state = NamePromptState {
        edit: HWND::default(),
        initial_value: initial_value.to_owned(),
        result: None,
        done: false,
        scale,
        theme_brush,
        edit_brush,
        body_font,
    };

    let mut owner_rect = RECT::default();
    // SAFETY: Querying owner bounds for positioning.
    unsafe {
        let _ = GetWindowRect(owner, &mut owner_rect);
    }
    let title_w = to_wide_null(title);
    // SAFETY: `state` outlives the modal loop below.
    let prompt = unsafe {
        CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN,
            owner_rect.left + sc(80.0),
            owner_rect.top + sc(80.0),
            sc(410.0),
            sc(120.0),
            Some(owner),
            None,
            Some(instance),
            Some((&raw mut state).cast::<c_void>()),
        )
        .unwrap_or_default()
    };
    if prompt.0.is_null() {
        return None;
    }
    apply_immersive_dark_title_bar(prompt, dark && !hc);

    // SAFETY: Running modal loop while `owner` is disabled.
    unsafe {
        let _ = EnableWindow(owner, false);
        let _ = ShowWindow(prompt, SW_SHOW);
        let mut msg = MSG::default();
        while !state.done && GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message == WM_KEYDOWN && msg.wParam.0 == VK_ESCAPE.0 as usize {
                let _ = SendMessageW(
                    prompt,
                    WM_COMMAND,
                    Some(WPARAM(IDCANCEL.0 as usize)),
                    Some(LPARAM(0)),
                );
                continue;
            }
            if !IsDialogMessageW(prompt, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let _ = EnableWindow(owner, true);
        let _ = SetForegroundWindow(owner);
        let _ = SetFocus(Some(owner));
    }

    state.result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_terminal_escapes_trailing_backslashes_and_cut_fallback_checks_seq() {
        assert_eq!(
            build_windows_terminal_command_line(r"C:\"),
            r#"wt.exe -d "C:\\""#
        );
        assert_eq!(
            build_windows_terminal_command_line(r"C:\Work\Proj\"),
            r#"wt.exe -d "C:\Work\Proj""#
        );

        let a = vec![r"C:\Dir\File.txt".to_owned()];
        let b = vec![r"c:\dir\file.txt".to_owned()];
        assert!(can_use_local_cut_clipboard_fallback(
            &a, &b, false, true, 77, 77
        ));
        assert!(!can_use_local_cut_clipboard_fallback(
            &a, &b, false, true, 78, 77
        ));
        assert!(!can_use_local_cut_clipboard_fallback(
            &a, &b, true, true, 77, 77
        ));
    }
}
