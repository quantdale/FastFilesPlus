//! Cross-thread conflict question & themed modal Win32 dialog (`ConflictDialog.*`).

use std::ffi::c_void;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ff_ui_core::file_ops::{ConflictChoice, ConflictDecision};
use ff_ui_core::ui_theme::{ColorF, UiMetrics, UiTypeRole, get_ui_theme, ui_type_size};
use ff_ui_win32::extended_path::{extended_length_path, strip_extended_length_prefix};
use ff_ui_win32::guards::{ModalOwnerGuard, OwnedHbrush, OwnedHfont};
use ff_ui_win32::native_chrome::{
    NativeExplorerTheme, apply_immersive_dark_title_bar, apply_native_explorer_theme,
};
use ff_ui_win32::ui_style::{system_high_contrast, to_colorref};
use ff_ui_win32::util::{dpi_scale_for_window, to_wide_null};
use parking_lot::{Condvar, Mutex};
use windows::Win32::Foundation::{
    COLORREF, FILETIME, HINSTANCE, HWND, LPARAM, LRESULT, RECT, SYSTEMTIME, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreatePen, CreateRoundRectRgn,
    CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER, DT_NOPREFIX, DT_SINGLELINE,
    DT_VCENTER, DeleteObject, DrawTextW, FW_NORMAL, FillRect, FrameRgn, GetMonitorInfoW,
    GetStockObject, GetSysColor, GetSysColorBrush, HBRUSH, HDC, HGDIOBJ, MONITOR_DEFAULTTONEAREST,
    MONITORINFO, MonitorFromWindow, NULL_BRUSH, OUT_DEFAULT_PRECIS, PS_SOLID, RDW_ALLCHILDREN,
    RDW_ERASE, RDW_INVALIDATE, Rectangle, RedrawWindow, SelectObject, SetBkColor, SetBkMode,
    SetTextColor, TRANSPARENT,
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_BASIC_INFO, GetFileAttributesExW, GetFileExInfoStandard,
    WIN32_FILE_ATTRIBUTE_DATA,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, ODS_FOCUS, ODS_SELECTED, ODT_BUTTON};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_OWNERDRAW, BS_PUSHBUTTON, CREATESTRUCTW,
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetClientRect,
    GetDlgCtrlID, GetMessageW, GetWindowLongPtrW, GetWindowRect, IDC_ARROW, IDCANCEL, IDOK,
    IsDialogMessageW, IsWindow, LoadCursorW, MSG, RegisterClassW, SW_SHOW, SendMessageW,
    SetForegroundWindow, SetWindowLongPtrW, ShowWindow, TranslateMessage, WINDOW_STYLE, WM_CLOSE,
    WM_COMMAND, WM_CTLCOLORBTN, WM_CTLCOLORDLG, WM_CTLCOLORSTATIC, WM_DRAWITEM, WM_ERASEBKGND,
    WM_GETFONT, WM_NCCREATE, WM_SETFONT, WM_SETTINGCHANGE, WM_THEMECHANGED, WNDCLASSW, WS_CAPTION,
    WS_CHILD, WS_CLIPCHILDREN, WS_EX_DLGMODALFRAME, WS_POPUP, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn FileTimeToLocalFileTime(
        lp_file_time: *const FILETIME,
        lp_local_file_time: *mut FILETIME,
    ) -> i32;
    fn FileTimeToSystemTime(lp_file_time: *const FILETIME, lp_system_time: *mut SYSTEMTIME) -> i32;
}
use windows_core::PCWSTR;

const K_REPLACE: usize = 1001;
const K_SKIP: usize = 1002;
const K_KEEP_BOTH: usize = 1003;
const K_APPLY_ALL: usize = 1004;
const K_HEADLINE_ID: i32 = 1100;
const BST_CHECKED_VAL: usize = 1;
const K_SS_NOPREFIX: u32 = 0x0080;
const K_SS_ENDELLIPSIS: u32 = 0x4000;

static DARK_THEME_ACTIVE: AtomicBool = AtomicBool::new(true);

/// Sets the global dark-theme hint used by modal conflict dialogs.
pub fn set_conflict_dialog_dark_theme(dark: bool) {
    DARK_THEME_ACTIVE.store(dark, Ordering::Relaxed);
}

/// Cross-thread conflict question shared between the STA `FileOperations` worker
/// and the UI thread handling `WM_APP_FILE_OPERATION_CONFLICT`.
#[derive(Debug)]
pub struct FileOperationConflictQuestion {
    pub source: String,
    pub destination: String,
    inner: Mutex<ConflictQuestionInner>,
    answered_cv: Condvar,
}

#[derive(Debug, Default)]
struct ConflictQuestionInner {
    decision: ConflictDecision,
    answered: bool,
}

impl FileOperationConflictQuestion {
    #[must_use]
    pub fn new(source: String, destination: String) -> Arc<Self> {
        Arc::new(Self {
            source,
            destination,
            inner: Mutex::new(ConflictQuestionInner::default()),
            answered_cv: Condvar::new(),
        })
    }

    pub fn answer(&self, decision: ConflictDecision) {
        let mut guard = self.inner.lock();
        guard.decision = decision;
        guard.answered = true;
        drop(guard);
        self.answered_cv.notify_all();
    }

    pub fn wait_for_answer(&self, stopping: &AtomicBool) -> ConflictDecision {
        let mut guard = self.inner.lock();
        while !guard.answered && !stopping.load(Ordering::Acquire) {
            self.answered_cv
                .wait_for(&mut guard, std::time::Duration::from_millis(100));
        }
        if guard.answered {
            guard.decision
        } else {
            ConflictDecision::default()
        }
    }
}

/// Maps `$Recycle.Bin` `$R...` backing filenames back to the restored destination filename.
#[must_use]
pub fn resolve_conflict_incoming_display_name(source: &str, destination: &str) -> String {
    let clean_source = strip_extended_length_prefix(source);
    let clean_dest = strip_extended_length_prefix(destination);
    let source_leaf = Path::new(&clean_source)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_owned();
    let dest_leaf = Path::new(&clean_dest)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_owned();

    if source_leaf.len() > 2
        && source_leaf.starts_with('$')
        && matches!(source_leaf.as_bytes()[1], b'R' | b'r')
        && !dest_leaf.is_empty()
        && clean_source
            .to_ascii_lowercase()
            .contains("\\$recycle.bin\\")
    {
        return dest_leaf;
    }

    if source_leaf.is_empty() {
        dest_leaf
    } else {
        source_leaf
    }
}

/// Facade struct exported as `ConflictDialog`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ConflictDialog;

impl ConflictDialog {
    #[must_use]
    pub fn resolve_incoming_display_name(source: &str, destination: &str) -> String {
        resolve_conflict_incoming_display_name(source, destination)
    }

    pub fn show(owner: HWND, source: &str, destination: &str) -> ConflictDecision {
        show_conflict_dialog(owner, source, destination)
    }
}

fn composite_over_colorref(overlay: ColorF, base: ColorF) -> COLORREF {
    let alpha = overlay.a;
    let blended = ColorF::new(
        base.r * (1.0 - alpha) + overlay.r * alpha,
        base.g * (1.0 - alpha) + overlay.g * alpha,
        base.b * (1.0 - alpha) + overlay.b * alpha,
        1.0,
    );
    to_colorref(blended)
}

fn format_size_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let kb = bytes as f64 / 1024.0;
    if kb < 1024.0 {
        return format!("{kb:.1} KB");
    }
    let mb = kb / 1024.0;
    if mb < 1024.0 {
        return format!("{mb:.1} MB");
    }
    format!("{:.1} GB", mb / 1024.0)
}

fn describe_side(path: &str) -> String {
    let ext = extended_length_path(path);
    let ext_w = to_wide_null(&ext);
    let path_w = to_wide_null(path);
    let mut data = WIN32_FILE_ATTRIBUTE_DATA::default();
    // SAFETY: `data` is valid stack storage and path pointers are NUL-terminated UTF-16.
    let ok = unsafe {
        GetFileAttributesExW(
            PCWSTR(ext_w.as_ptr()),
            GetFileExInfoStandard,
            (&raw mut data).cast::<c_void>(),
        )
        .is_ok()
            || GetFileAttributesExW(
                PCWSTR(path_w.as_ptr()),
                GetFileExInfoStandard,
                (&raw mut data).cast::<c_void>(),
            )
            .is_ok()
    };
    if !ok {
        return "Size unknown".to_owned();
    }

    let mut local_ft = FILETIME::default();
    let mut st = SYSTEMTIME::default();
    // SAFETY: Converting Win32 `FILETIME` to local `SYSTEMTIME`.
    let modified = unsafe {
        if FileTimeToLocalFileTime(&data.ftLastWriteTime, &raw mut local_ft) != 0
            && FileTimeToSystemTime(&local_ft, &raw mut st) != 0
        {
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02}",
                st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute
            )
        } else {
            String::new()
        }
    };

    if (data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
        if modified.is_empty() {
            "Folder".to_owned()
        } else {
            format!("Folder \u{2022} Modified {modified}")
        }
    } else {
        let size = (u64::from(data.nFileSizeHigh) << 32) | u64::from(data.nFileSizeLow);
        let size_text = format_size_bytes(size);
        if modified.is_empty() {
            size_text
        } else {
            format!("{size_text} \u{2022} Modified {modified}")
        }
    }
}

struct DialogState {
    result: ConflictDecision,
    apply_all: HWND,
    theme_brush: Option<OwnedHbrush>,
    scale: f32,
}

fn draw_replace_button(item: &DRAWITEMSTRUCT, scale: f32) {
    let dc = item.hDC;
    let rect = item.rcItem;
    let dark = DARK_THEME_ACTIVE.load(Ordering::Relaxed);
    let theme = get_ui_theme(dark);
    let hc = system_high_contrast();
    let pressed = (item.itemState.0 & ODS_SELECTED.0) != 0;

    let fill_base = if hc {
        // SAFETY: `GetSysColor` returns valid Win32 color values.
        ColorF::from_colorref(unsafe { GetSysColor(windows::Win32::Graphics::Gdi::COLOR_BTNFACE) })
    } else {
        theme.surface_elevated
    };
    let fill = if pressed {
        composite_over_colorref(theme.press_overlay, fill_base)
    } else {
        to_colorref(fill_base)
    };

    // SAFETY: Creating temporary GDI brush/pen/rgn for `WM_DRAWITEM` and deleting before return.
    unsafe {
        if let Some(brush) = OwnedHbrush::from_raw(CreateSolidBrush(fill)) {
            FillRect(dc, &rect, brush.as_raw());
        }
        let border_color = if hc {
            COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOWTEXT))
        } else {
            to_colorref(theme.warning)
        };
        let pen = CreatePen(PS_SOLID, 1, border_color);
        if !pen.0.is_null() {
            let old_pen = SelectObject(dc, HGDIOBJ(pen.0));
            let hollow = GetStockObject(NULL_BRUSH);
            let old_brush = SelectObject(dc, hollow);
            let _ = Rectangle(dc, rect.left, rect.top, rect.right, rect.bottom);
            SelectObject(dc, old_pen);
            SelectObject(dc, old_brush);
            let _ = DeleteObject(HGDIOBJ(pen.0));
        }
        if (item.itemState.0 & ODS_FOCUS.0) != 0 {
            let ring = RECT {
                left: rect.left + 2,
                top: rect.top + 2,
                right: rect.right - 2,
                bottom: rect.bottom - 2,
            };
            let focus_color = if hc {
                COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOWTEXT))
            } else {
                to_colorref(theme.focus_stroke)
            };
            if let Some(frame) = OwnedHbrush::from_raw(CreateSolidBrush(focus_color)) {
                let radius = (UiMetrics::RADIUS_FIELD * scale + 0.5) as i32;
                let rgn = CreateRoundRectRgn(
                    ring.left,
                    ring.top,
                    ring.right,
                    ring.bottom,
                    radius * 2,
                    radius * 2,
                );
                if !rgn.0.is_null() {
                    let _ = FrameRgn(dc, rgn, frame.as_raw(), 2, 2);
                    let _ = DeleteObject(HGDIOBJ(rgn.0));
                }
            }
        }
        let font = SendMessageW(item.hwndItem, WM_GETFONT, Some(WPARAM(0)), Some(LPARAM(0)));
        let prev_font = if font.0 != 0 {
            Some(SelectObject(dc, HGDIOBJ(font.0 as *mut c_void)))
        } else {
            None
        };
        SetBkMode(dc, TRANSPARENT);
        let text_col = if hc {
            COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOWTEXT))
        } else {
            to_colorref(theme.text)
        };
        SetTextColor(dc, text_col);
        let mut label: Vec<u16> = "Replace".encode_utf16().collect();
        let mut draw_rect = rect;
        DrawTextW(
            dc,
            &mut label,
            &mut draw_rect,
            DT_SINGLELINE | DT_VCENTER | DT_CENTER | DT_NOPREFIX,
        );
        if let Some(pf) = prev_font
            && !pf.is_invalid()
        {
            SelectObject(dc, pf);
        }
    }
}

unsafe extern "system" fn conflict_dialog_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Reading/writing `GWLP_USERDATA` owned by `show_conflict_dialog`'s stack frame.
    unsafe {
        let mut state_ptr = GetWindowLongPtrW(window, GWLP_USERDATA) as *mut DialogState;
        if message == WM_NCCREATE && lparam.0 != 0 {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            state_ptr = cs.lpCreateParams.cast::<DialogState>();
            SetWindowLongPtrW(window, GWLP_USERDATA, state_ptr as isize);
        }
        let Some(state) = state_ptr.as_mut() else {
            return DefWindowProcW(window, message, wparam, lparam);
        };

        if message == WM_COMMAND {
            let mut cmd = wparam.0 & 0xFFFF;
            if cmd == IDOK.0 as usize {
                // Enter acts on the focused button, and otherwise on the safe default.
                let focused = GetDlgCtrlID(GetFocus()) as usize;
                let is_button = [K_REPLACE, K_KEEP_BOTH, IDCANCEL.0 as usize].contains(&focused);
                cmd = if is_button { focused } else { K_SKIP };
            }
            let choice = match cmd {
                K_REPLACE => ConflictChoice::Replace,
                K_SKIP => ConflictChoice::Skip,
                K_KEEP_BOTH => ConflictChoice::KeepBoth,
                x if x == IDCANCEL.0 as usize => ConflictChoice::Cancel,
                _ => return DefWindowProcW(window, message, wparam, lparam),
            };
            let checked = SendMessageW(
                state.apply_all,
                BM_GETCHECK,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0 as usize
                == BST_CHECKED_VAL;
            state.result = ConflictDecision {
                choice,
                apply_to_all_remaining: checked,
            };
            let _ = DestroyWindow(window);
            return LRESULT(0);
        }
        if message == WM_CLOSE {
            state.result = ConflictDecision {
                choice: ConflictChoice::Cancel,
                apply_to_all_remaining: false,
            };
            let _ = DestroyWindow(window);
            return LRESULT(0);
        }
        if message == WM_THEMECHANGED || message == WM_SETTINGCHANGE {
            let dark = DARK_THEME_ACTIVE.load(Ordering::Relaxed);
            let hc = system_high_contrast();
            let bg = if hc {
                COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOW))
            } else {
                to_colorref(get_ui_theme(dark).background)
            };
            state.theme_brush = OwnedHbrush::from_raw(CreateSolidBrush(bg));
            apply_immersive_dark_title_bar(window, dark && !hc);
            let _ = RedrawWindow(
                Some(window),
                None,
                None,
                RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN,
            );
            return LRESULT(0);
        }
        if message == WM_ERASEBKGND
            && let Some(brush) = state.theme_brush.as_ref()
        {
            let mut client = RECT::default();
            let _ = GetClientRect(window, &mut client);
            FillRect(HDC(wparam.0 as *mut c_void), &client, brush.as_raw());
            return LRESULT(1);
        }
        if message == WM_CTLCOLORDLG || message == WM_CTLCOLORSTATIC {
            let hdc = HDC(wparam.0 as *mut c_void);
            let hc = system_high_contrast();
            if hc {
                SetTextColor(
                    hdc,
                    COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOWTEXT)),
                );
                SetBkColor(
                    hdc,
                    COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOW)),
                );
                let br = state.theme_brush.as_ref().map_or_else(
                    || GetSysColorBrush(windows::Win32::Graphics::Gdi::COLOR_WINDOW),
                    |b| b.as_raw(),
                );
                return LRESULT(br.0 as isize);
            }
            let dark = DARK_THEME_ACTIVE.load(Ordering::Relaxed);
            let theme = get_ui_theme(dark);
            let ctrl_id = GetDlgCtrlID(HWND(lparam.0 as *mut c_void));
            let headline = ctrl_id == K_HEADLINE_ID;
            SetTextColor(
                hdc,
                to_colorref(if headline {
                    theme.text
                } else {
                    theme.text_secondary
                }),
            );
            SetBkColor(hdc, to_colorref(theme.background));
            if let Some(brush) = state.theme_brush.as_ref() {
                return LRESULT(brush.as_raw().0 as isize);
            }
        }
        if message == WM_CTLCOLORBTN {
            let hdc = HDC(wparam.0 as *mut c_void);
            let hc = system_high_contrast();
            if hc {
                SetBkColor(
                    hdc,
                    COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOW)),
                );
                SetTextColor(
                    hdc,
                    COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOWTEXT)),
                );
                let br = state.theme_brush.as_ref().map_or_else(
                    || GetSysColorBrush(windows::Win32::Graphics::Gdi::COLOR_WINDOW),
                    |b| b.as_raw(),
                );
                return LRESULT(br.0 as isize);
            }
            let theme = get_ui_theme(DARK_THEME_ACTIVE.load(Ordering::Relaxed));
            SetBkColor(hdc, to_colorref(theme.background));
            SetTextColor(hdc, to_colorref(theme.text));
            if let Some(brush) = state.theme_brush.as_ref() {
                return LRESULT(brush.as_raw().0 as isize);
            }
        }
        if message == WM_DRAWITEM {
            let item = &*(lparam.0 as *const DRAWITEMSTRUCT);
            if item.CtlType == ODT_BUTTON && item.CtlID == K_REPLACE as u32 {
                draw_replace_button(item, state.scale);
                return LRESULT(1);
            }
        }

        DefWindowProcW(window, message, wparam, lparam)
    }
}

#[allow(clippy::too_many_arguments)]
fn create_static_control(
    parent: HWND,
    text: &str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    ctrl_id: isize,
    font: Option<&OwnedHfont>,
) -> HWND {
    let cls = to_wide_null("STATIC");
    let txt = to_wide_null(text);
    // SAFETY: Creating child `STATIC` control inside valid `parent` window.
    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            PCWSTR(cls.as_ptr()),
            PCWSTR(txt.as_ptr()),
            // File names may contain `&`. A name that is too long ends in dots.
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(K_SS_NOPREFIX | K_SS_ENDELLIPSIS),
            x,
            y,
            w,
            h,
            Some(parent),
            Some(windows::Win32::UI::WindowsAndMessaging::HMENU(
                ctrl_id as *mut c_void,
            )),
            None,
            None,
        )
        .unwrap_or_default()
    };
    if !hwnd.0.is_null()
        && let Some(f) = font
    {
        // SAFETY: Applying `HFONT` via `WM_SETFONT`.
        unsafe {
            let _ = SendMessageW(
                hwnd,
                WM_SETFONT,
                Some(WPARAM(f.as_raw().0 as usize)),
                Some(LPARAM(1)),
            );
        }
    }
    hwnd
}

/// Shows the modal conflict dialog centered over `owner` and returns the user's choice.
pub fn show_conflict_dialog(owner: HWND, source: &str, destination: &str) -> ConflictDecision {
    let class_name = to_wide_null("FastFilesConflictDialog");
    // SAFETY: Registering the conflict dialog window class once per process.
    let instance: HINSTANCE = unsafe { GetModuleHandleW(None).unwrap_or_default().into() };
    // SAFETY: Loading standard arrow cursor from system resources.
    let arrow_cursor = unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() };
    let wc = WNDCLASSW {
        lpfnWndProc: Some(conflict_dialog_proc),
        hInstance: instance,
        hCursor: arrow_cursor,
        hbrBackground: HBRUSH(
            ((windows::Win32::Graphics::Gdi::COLOR_WINDOW.0 + 1) as isize) as *mut c_void,
        ),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    // SAFETY: Class name and wndproc remain valid for the process lifetime.
    unsafe {
        let _ = RegisterClassW(&wc);
    }

    let scale = dpi_scale_for_window(owner);
    let sc = |dip: i32| -> i32 { (dip as f32 * scale + 0.5) as i32 };
    let segoe = to_wide_null("Segoe UI");
    // SAFETY: Creating DPI-scaled GDI fonts for dialog labels and buttons.
    let body_font = unsafe {
        OwnedHfont::from_raw(CreateFontW(
            -sc(ui_type_size(UiTypeRole::Body) as i32),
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
        ))
    };
    // SAFETY: Creating DPI-scaled caption GDI font.
    let caption_font = unsafe {
        OwnedHfont::from_raw(CreateFontW(
            -sc(ui_type_size(UiTypeRole::Caption) as i32),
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
        ))
    };

    let width = sc(660);
    let height = sc(320);
    let mut owner_rect = RECT::default();
    // SAFETY: Querying owner window placement for centering.
    unsafe {
        let _ = GetWindowRect(owner, &mut owner_rect);
    }
    let mut x = owner_rect.left + ((owner_rect.right - owner_rect.left) - width) / 2;
    let mut y = owner_rect.top + ((owner_rect.bottom - owner_rect.top) - height) / 2;
    // SAFETY: Clamping centered rectangle to monitor work area.
    unsafe {
        let mon = MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST);
        if !mon.0.is_null() {
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(mon, &raw mut mi).as_bool() {
                let work = mi.rcWork;
                if x + width > work.right {
                    x = work.right - width;
                }
                if y + height > work.bottom {
                    y = work.bottom - height;
                }
                if x < work.left {
                    x = work.left;
                }
                if y < work.top {
                    y = work.top;
                }
            }
        }
    }

    let dark = DARK_THEME_ACTIVE.load(Ordering::Relaxed);
    let hc = system_high_contrast();
    let bg_color = if hc {
        // SAFETY: `GetSysColor` returns valid Win32 color value.
        COLORREF(unsafe { GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOW) })
    } else {
        to_colorref(get_ui_theme(dark).background)
    };
    // SAFETY: Creating themed background brush owned by `state`.
    let theme_brush = OwnedHbrush::from_raw(unsafe { CreateSolidBrush(bg_color) });
    let mut state = DialogState {
        result: ConflictDecision::default(),
        apply_all: HWND::default(),
        theme_brush,
        scale,
    };

    let title = to_wide_null("File name conflict");
    // SAFETY: `state` lives on this stack frame until the modal loop terminates and `dialog` is destroyed.
    let dialog = unsafe {
        CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN,
            x,
            y,
            width,
            height,
            Some(owner),
            None,
            Some(instance),
            Some((&raw mut state).cast::<c_void>()),
        )
        .unwrap_or_default()
    };
    if dialog.0.is_null() {
        return ConflictDecision::default();
    }

    apply_immersive_dark_title_bar(dialog, dark && !hc);

    let dest_clean = strip_extended_length_prefix(destination);
    let dest_name = Path::new(&dest_clean)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_owned();
    let source_name = resolve_conflict_incoming_display_name(source, destination);
    let headline = format!("\u{2018}{dest_name}\u{2019} already exists in the destination folder.");
    let _headline_lbl = create_static_control(
        dialog,
        &headline,
        sc(24),
        sc(16),
        width - sc(48),
        sc(24),
        K_HEADLINE_ID as isize,
        body_font.as_ref(),
    );

    let src_detail = describe_side(source);
    let dst_detail = describe_side(destination);
    let cols = [
        (
            "Incoming",
            source_name.as_str(),
            src_detail.as_str(),
            sc(24),
        ),
        (
            "Already there",
            dest_name.as_str(),
            dst_detail.as_str(),
            sc(344),
        ),
    ];
    for (hdr, name, detail, col_x) in cols {
        let _ = create_static_control(
            dialog,
            hdr,
            col_x,
            sc(52),
            sc(280),
            sc(18),
            0,
            caption_font.as_ref(),
        );
        let _ = create_static_control(
            dialog,
            name,
            col_x,
            sc(74),
            sc(290),
            sc(22),
            0,
            body_font.as_ref(),
        );
        let _ = create_static_control(
            dialog,
            detail,
            col_x,
            sc(98),
            sc(290),
            sc(18),
            0,
            caption_font.as_ref(),
        );
    }

    let btn_cls = to_wide_null("BUTTON");
    let apply_txt = to_wide_null("Do this for all remaining conflicts");
    // SAFETY: Creating child checkbox and action buttons inside `dialog`.
    unsafe {
        state.apply_all = CreateWindowExW(
            Default::default(),
            PCWSTR(btn_cls.as_ptr()),
            PCWSTR(apply_txt.as_ptr()),
            WS_CHILD
                | WS_VISIBLE
                | WS_TABSTOP
                | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
            sc(24),
            sc(134),
            sc(380),
            sc(24),
            Some(dialog),
            Some(windows::Win32::UI::WindowsAndMessaging::HMENU(
                K_APPLY_ALL as *mut c_void,
            )),
            None,
            None,
        )
        .unwrap_or_default();
        if let Some(f) = caption_font.as_ref() {
            let _ = SendMessageW(
                state.apply_all,
                WM_SETFONT,
                Some(WPARAM(f.as_raw().0 as usize)),
                Some(LPARAM(1)),
            );
        }
    }

    let _warning = create_static_control(
        dialog,
        "Replacing overwrites the existing file. Skip writes nothing; Keep both renames the incoming copy.",
        sc(24),
        sc(168),
        width - sc(48),
        sc(18),
        0,
        caption_font.as_ref(),
    );

    let make_btn = |text: &str, style: i32, bx: i32, bw: i32, id: usize| -> HWND {
        let txt = to_wide_null(text);
        // SAFETY: Creating child button inside `dialog`.
        let h = unsafe {
            CreateWindowExW(
                Default::default(),
                PCWSTR(btn_cls.as_ptr()),
                PCWSTR(txt.as_ptr()),
                WS_CHILD
                    | WS_VISIBLE
                    | WS_TABSTOP
                    | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(style as u32),
                bx,
                sc(206),
                bw,
                sc(34),
                Some(dialog),
                Some(windows::Win32::UI::WindowsAndMessaging::HMENU(
                    id as *mut c_void,
                )),
                None,
                None,
            )
            .unwrap_or_default()
        };
        if !h.0.is_null()
            && let Some(f) = body_font.as_ref()
        {
            // SAFETY: Applying body font to button.
            unsafe {
                let _ = SendMessageW(
                    h,
                    WM_SETFONT,
                    Some(WPARAM(f.as_raw().0 as usize)),
                    Some(LPARAM(1)),
                );
            }
        }
        h
    };

    let _replace = make_btn("Replace", BS_OWNERDRAW, sc(24), sc(128), K_REPLACE);
    let skip = make_btn("Skip", BS_DEFPUSHBUTTON, sc(164), sc(120), K_SKIP);
    let keep = make_btn("Keep both", BS_PUSHBUTTON, sc(296), sc(120), K_KEEP_BOTH);
    let cancel = make_btn(
        "Cancel",
        BS_PUSHBUTTON,
        width - sc(144),
        sc(120),
        IDCANCEL.0 as usize,
    );

    for ctl in [state.apply_all, skip, keep, cancel] {
        apply_native_explorer_theme(ctl, dark && !hc, NativeExplorerTheme::Explorer);
    }

    // SAFETY: Running nested modal message loop while `owner` is disabled.
    unsafe {
        let _owner_guard = ModalOwnerGuard::new(owner);
        let _ = ShowWindow(dialog, SW_SHOW);
        let _ = SetForegroundWindow(dialog);
        let _ = SetFocus(Some(skip));
        let mut msg = MSG::default();
        while IsWindow(Some(dialog)).as_bool() && GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if !IsDialogMessageW(dialog, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    // Keep unused import suppression clean.
    let _ = std::mem::size_of::<FILE_BASIC_INFO>();
    state.result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_recycle_bin_incoming_display_name() {
        assert_eq!(
            resolve_conflict_incoming_display_name(
                r"C:\$Recycle.Bin\S-1-5-21-100\$RABC123.txt",
                r"C:\Work\Report.txt"
            ),
            "Report.txt"
        );
        assert_eq!(
            resolve_conflict_incoming_display_name(r"C:\Src\Draft.txt", r"C:\Dst\Draft.txt"),
            "Draft.txt"
        );
    }

    #[test]
    fn describe_side_resolves_long_path_recycle_bin_metadata() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let seg = "c".repeat(55);
        let mut deep = tmp.path().to_path_buf();
        for _ in 0..5 {
            deep = deep.join(&seg);
        }
        let recycle_sid = deep.join("$Recycle.Bin").join("S-1-5-21-999");
        let ext_recycle = extended_length_path(&recycle_sid.to_string_lossy());
        std::fs::create_dir_all(&ext_recycle).expect("create deep dirs");

        let recycled_file = recycle_sid.join("$R123456.txt");
        let dest_file = deep.join("restored-long.txt");
        let raw_recycled = recycled_file.to_string_lossy().into_owned();
        let raw_dest = dest_file.to_string_lossy().into_owned();
        assert!(raw_dest.len() > 260, "fixture must exceed MAX_PATH");

        std::fs::write(
            extended_length_path(&raw_recycled),
            b"recycled-long-21bytes",
        )
        .expect("write recycled");
        std::fs::write(extended_length_path(&raw_dest), b"existing-13by").expect("write dest");

        assert_eq!(
            resolve_conflict_incoming_display_name(&raw_recycled, &raw_dest),
            "restored-long.txt"
        );
        let src_desc = describe_side(&raw_recycled);
        let dst_desc = describe_side(&raw_dest);
        assert!(
            src_desc.contains("21 B") && !src_desc.contains("Size unknown"),
            "unexpected src_desc: {src_desc}"
        );
        assert!(
            dst_desc.contains("13 B") && !dst_desc.contains("Size unknown"),
            "unexpected dst_desc: {dst_desc}"
        );
    }

    #[test]
    fn conflict_question_cross_thread_answer_and_stop_abort() {
        let q = FileOperationConflictQuestion::new(r"C:\a.txt".into(), r"C:\b.txt".into());
        let q_clone = Arc::clone(&q);
        let stopping = AtomicBool::new(false);
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(15));
            q_clone.answer(ConflictDecision {
                choice: ConflictChoice::KeepBoth,
                apply_to_all_remaining: true,
            });
        });
        let ans = q.wait_for_answer(&stopping);
        assert_eq!(ans.choice, ConflictChoice::KeepBoth);
        assert!(ans.apply_to_all_remaining);
        t.join().expect("join");

        let q2 = FileOperationConflictQuestion::new(r"C:\a.txt".into(), r"C:\b.txt".into());
        let stop2 = AtomicBool::new(true);
        let aborted = q2.wait_for_answer(&stop2);
        assert_eq!(aborted.choice, ConflictChoice::Cancel);
    }
}
