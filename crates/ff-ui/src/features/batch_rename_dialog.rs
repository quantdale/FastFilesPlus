//! Interactive Batch Rename Win32 dialog with live preview backed by
//! `ff_ui_core::file_ops::compute_batch_rename_plan` (`BatchRenameDialog.*`).

use std::collections::HashMap;
use std::ffi::c_void;
use std::path::Path;

use ff_ui_core::file_ops::{
    BatchRenameCase, BatchRenameEntry, BatchRenameOptions, compute_batch_rename_plan,
};
use ff_ui_core::ui_theme::get_ui_theme;
use ff_ui_win32::dark_dialog::{DarkStrip, erase_dialog_background};
use ff_ui_win32::extended_path::extended_length_path;
use ff_ui_win32::guards::{ModalOwnerGuard, OwnedHbrush, OwnedHfont};
use ff_ui_win32::native_chrome::{
    NativeExplorerTheme, apply_immersive_dark_title_bar, apply_native_explorer_theme,
};
use ff_ui_win32::ui_style::{system_high_contrast, to_colorref};
use ff_ui_win32::util::{dpi_scale_for_window, from_wide, to_wide_null};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET,
    DEFAULT_PITCH, FW_NORMAL, GetSysColor, HBRUSH, HDC, InvalidateRect, OUT_DEFAULT_PRECIS,
    SetBkColor, SetTextColor,
};
use windows::Win32::Storage::FileSystem::{GetFileAttributesW, INVALID_FILE_ATTRIBUTES};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    LVCF_FMT, LVCF_TEXT, LVCF_WIDTH, LVCFMT_LEFT, LVCOLUMNW, LVIF_TEXT, LVITEMW,
    LVM_DELETEALLITEMS, LVM_INSERTCOLUMNW, LVM_INSERTITEMW, LVM_SETBKCOLOR, LVM_SETCOLUMNWIDTH,
    LVM_SETEXTENDEDLISTVIEWSTYLE, LVM_SETITEMTEXTW, LVM_SETTEXTBKCOLOR, LVM_SETTEXTCOLOR,
    LVS_EX_FULLROWSELECT, LVS_REPORT, LVS_SHOWSELALWAYS, LVS_SINGLESEL, WC_LISTVIEWW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetFocus, IsWindowEnabled, SetFocus,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, BeginDeferWindowPos,
    CB_ADDSTRING, CB_GETCURSEL, CB_SETCURSEL, CBN_SELCHANGE, CBS_DROPDOWNLIST, CREATESTRUCTW,
    CreateWindowExW, DefWindowProcW, DeferWindowPos, DestroyWindow, DispatchMessageW, EN_CHANGE,
    ES_AUTOHSCROLL, EndDeferWindowPos, GWLP_USERDATA, GetMessageW, GetWindowLongPtrW,
    GetWindowRect, GetWindowTextLengthW, GetWindowTextW, HMENU, IDC_ARROW, IDCANCEL, IDOK,
    IsDialogMessageW, IsWindow, KillTimer, LoadCursorW, MSG, RegisterClassW, SW_SHOW,
    SWP_NOACTIVATE, SWP_NOZORDER, SendMessageW, SetForegroundWindow, SetTimer, SetWindowLongPtrW,
    SetWindowPos, SetWindowTextW, ShowWindow, TranslateMessage, WINDOW_STYLE, WM_CLOSE, WM_COMMAND,
    WM_CREATE, WM_CTLCOLORBTN, WM_CTLCOLOREDIT, WM_CTLCOLORLISTBOX, WM_CTLCOLORSTATIC, WM_DESTROY,
    WM_DPICHANGED, WM_ERASEBKGND, WM_NCCREATE, WM_SETFONT, WM_SETREDRAW, WM_SETTINGCHANGE,
    WM_THEMECHANGED, WM_TIMER, WNDCLASSW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN,
    WS_EX_CLIENTEDGE, WS_EX_DLGMODALFRAME, WS_POPUP, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};
use windows_core::PCWSTR;

const K_ID_FIND: usize = 101;
const K_ID_REPLACE: usize = 102;
const K_ID_REGEX: usize = 103;
const K_ID_CASE_SENS: usize = 104;
const K_ID_PREFIX: usize = 105;
const K_ID_SUFFIX: usize = 106;
const K_ID_COUNTER: usize = 107;
const K_ID_START_NUM: usize = 108;
const K_ID_PAD_NUM: usize = 109;
const K_ID_CASE_COMBO: usize = 110;
const K_ID_EXT_EDIT: usize = 111;
const K_ID_LIST: usize = 112;
const K_ID_APPLY: usize = 113;
const K_ID_CANCEL: usize = 114;
const K_ID_STATUS: usize = 115;
const K_ID_STEP_NUM: usize = 116;
const BST_CHECKED_VAL: usize = 1;
/// The preview follows typing after this pause: it looks up every proposed name on the disk.
const K_PREVIEW_DELAY_MS: u32 = 150;
const K_PREVIEW_TIMER: usize = 1;

/// Facade struct exported as `BatchRenameDialog`.
#[derive(Debug, Clone, Copy, Default)]
pub struct BatchRenameDialog;

impl BatchRenameDialog {
    #[must_use]
    pub fn show(owner: HWND, source_paths: &[String], dark_theme: bool) -> Vec<(String, String)> {
        show_batch_rename_dialog(owner, source_paths, dark_theme)
    }
}

struct DialogState {
    sources: Vec<String>,
    is_dir: HashMap<String, bool>,
    /// The options changed after the plan was made.
    preview_due: bool,
    plan: Vec<BatchRenameEntry>,
    result: Vec<(String, String)>,
    dark_theme: bool,
    confirmed: bool,
    done: bool,
    font: Option<OwnedHfont>,
    bg_brush: Option<OwnedHbrush>,
    dark_header: Option<DarkStrip>,
    edit_brush: Option<OwnedHbrush>,
    find_label: HWND,
    find_edit: HWND,
    replace_label: HWND,
    replace_edit: HWND,
    regex_check: HWND,
    case_sens_check: HWND,
    prefix_label: HWND,
    prefix_edit: HWND,
    suffix_label: HWND,
    suffix_edit: HWND,
    counter_check: HWND,
    start_label: HWND,
    start_edit: HWND,
    step_label: HWND,
    step_edit: HWND,
    pad_label: HWND,
    pad_edit: HWND,
    case_label: HWND,
    case_combo: HWND,
    ext_label: HWND,
    ext_edit: HWND,
    list_view: HWND,
    status_label: HWND,
    apply_btn: HWND,
    cancel_btn: HWND,
}

impl DialogState {
    fn new(sources: Vec<String>, dark_theme: bool) -> Self {
        let is_dir = sources
            .iter()
            .map(|p| (p.clone(), Path::new(p).is_dir()))
            .collect();
        Self {
            sources,
            is_dir,
            preview_due: false,
            plan: Vec::new(),
            result: Vec::new(),
            dark_theme,
            confirmed: false,
            done: false,
            font: None,
            bg_brush: None,
            dark_header: None,
            edit_brush: None,
            find_label: HWND::default(),
            find_edit: HWND::default(),
            replace_label: HWND::default(),
            replace_edit: HWND::default(),
            regex_check: HWND::default(),
            case_sens_check: HWND::default(),
            prefix_label: HWND::default(),
            prefix_edit: HWND::default(),
            suffix_label: HWND::default(),
            suffix_edit: HWND::default(),
            counter_check: HWND::default(),
            start_label: HWND::default(),
            start_edit: HWND::default(),
            step_label: HWND::default(),
            step_edit: HWND::default(),
            pad_label: HWND::default(),
            pad_edit: HWND::default(),
            case_label: HWND::default(),
            case_combo: HWND::default(),
            ext_label: HWND::default(),
            ext_edit: HWND::default(),
            list_view: HWND::default(),
            status_label: HWND::default(),
            apply_btn: HWND::default(),
            cancel_btn: HWND::default(),
        }
    }

    fn read_edit(hwnd: HWND) -> String {
        if hwnd.0.is_null() {
            return String::new();
        }
        // SAFETY: `hwnd` is an owned child edit control; reading its text into a bounded UTF-16 buffer.
        unsafe {
            let len = GetWindowTextLengthW(hwnd);
            if len <= 0 {
                return String::new();
            }
            let mut buf = vec![0u16; (len as usize) + 1];
            let copied = GetWindowTextW(hwnd, &mut buf);
            from_wide(&buf[..copied as usize])
        }
    }

    fn apply_theme_resources(&mut self, hwnd: HWND) {
        let hc = system_high_contrast();
        let theme = get_ui_theme(self.dark_theme);
        // SAFETY: Querying Win32 colors and creating solid GDI brushes.
        let (bg_col, edit_col, txt_col) = unsafe {
            if hc {
                (
                    COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOW)),
                    COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOW)),
                    COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOWTEXT)),
                )
            } else {
                (
                    to_colorref(theme.background),
                    to_colorref(theme.surface_elevated),
                    to_colorref(theme.text),
                )
            }
        };
        // SAFETY: Creating GDI brushes stored in RAII wrappers.
        unsafe {
            self.bg_brush = OwnedHbrush::from_raw(CreateSolidBrush(bg_col));
            self.edit_brush = OwnedHbrush::from_raw(CreateSolidBrush(edit_col));
        }
        apply_immersive_dark_title_bar(hwnd, self.dark_theme && !hc);

        let use_dark = self.dark_theme && !hc;
        for ctl in [
            self.find_edit,
            self.replace_edit,
            self.prefix_edit,
            self.suffix_edit,
            self.start_edit,
            self.step_edit,
            self.pad_edit,
            self.ext_edit,
            self.case_combo,
        ] {
            apply_native_explorer_theme(ctl, use_dark, NativeExplorerTheme::Combo);
        }
        for ctl in [
            self.regex_check,
            self.case_sens_check,
            self.counter_check,
            self.list_view,
            self.apply_btn,
            self.cancel_btn,
        ] {
            apply_native_explorer_theme(ctl, use_dark, NativeExplorerTheme::Explorer);
        }
        if let Some(header) = self.dark_header.as_mut() {
            header.set_dark(use_dark);
        }
        if !self.list_view.0.is_null() {
            // SAFETY: Configuring ListView background/text colors via `LVM_SET*COLOR`.
            unsafe {
                let _ = SendMessageW(
                    self.list_view,
                    LVM_SETBKCOLOR,
                    Some(WPARAM(0)),
                    Some(LPARAM(edit_col.0 as isize)),
                );
                let _ = SendMessageW(
                    self.list_view,
                    LVM_SETTEXTBKCOLOR,
                    Some(WPARAM(0)),
                    Some(LPARAM(edit_col.0 as isize)),
                );
                let _ = SendMessageW(
                    self.list_view,
                    LVM_SETTEXTCOLOR,
                    Some(WPARAM(0)),
                    Some(LPARAM(txt_col.0 as isize)),
                );
            }
        }
        // SAFETY: Requesting full repaint after theme change.
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, true);
        }
    }

    fn layout_controls(&mut self, hwnd: HWND) {
        let dpi = dpi_scale_for_window(hwnd);
        let sc = |dip: i32| -> i32 { (dip as f32 * dpi + 0.5) as i32 };
        let segoe = to_wide_null("Segoe UI");
        // SAFETY: Creating DPI-scaled font for child controls.
        self.font = OwnedHfont::from_raw(unsafe {
            CreateFontW(
                -sc(14),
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

        let font_wparam = self.font.as_ref().map_or(0, |f| f.as_raw().0 as usize);
        // SAFETY: Batching child window positions with `BeginDeferWindowPos` / `EndDeferWindowPos`.
        unsafe {
            let mut hdwp = BeginDeferWindowPos(24).unwrap_or_default();
            let mut place = |ctl: HWND, x: i32, y: i32, w: i32, h: i32| {
                if ctl.0.is_null() {
                    return;
                }
                if font_wparam != 0 {
                    let _ =
                        SendMessageW(ctl, WM_SETFONT, Some(WPARAM(font_wparam)), Some(LPARAM(0)));
                }
                if !hdwp.0.is_null()
                    && let Ok(next) = DeferWindowPos(
                        hdwp,
                        ctl,
                        None,
                        sc(x),
                        sc(y),
                        sc(w),
                        sc(h),
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    )
                {
                    hdwp = next;
                } else {
                    let _ = SetWindowPos(
                        ctl,
                        None,
                        sc(x),
                        sc(y),
                        sc(w),
                        sc(h),
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            };

            place(self.find_label, 16, 16, 66, 20);
            place(self.find_edit, 86, 14, 190, 24);
            place(self.replace_label, 292, 16, 62, 20);
            place(self.replace_edit, 358, 14, 190, 24);
            place(self.regex_check, 564, 16, 70, 20);
            place(self.case_sens_check, 638, 16, 98, 20);

            place(self.prefix_label, 16, 48, 66, 20);
            place(self.prefix_edit, 86, 46, 190, 24);
            place(self.suffix_label, 292, 48, 62, 20);
            place(self.suffix_edit, 358, 46, 190, 24);
            place(self.counter_check, 564, 48, 172, 20);

            place(self.case_label, 16, 80, 66, 20);
            place(self.case_combo, 86, 78, 124, 120);
            place(self.ext_label, 222, 80, 70, 20);
            place(self.ext_edit, 296, 78, 80, 24);
            place(self.start_label, 390, 80, 40, 20);
            place(self.start_edit, 432, 78, 46, 24);
            place(self.step_label, 490, 80, 36, 20);
            place(self.step_edit, 528, 78, 46, 24);
            place(self.pad_label, 586, 80, 32, 20);
            place(self.pad_edit, 620, 78, 42, 24);

            place(self.list_view, 16, 114, 720, 310);
            if !self.list_view.0.is_null() {
                let _ = SendMessageW(
                    self.list_view,
                    LVM_SETCOLUMNWIDTH,
                    Some(WPARAM(0)),
                    Some(LPARAM(sc(260) as isize)),
                );
                let _ = SendMessageW(
                    self.list_view,
                    LVM_SETCOLUMNWIDTH,
                    Some(WPARAM(1)),
                    Some(LPARAM(sc(280) as isize)),
                );
                let _ = SendMessageW(
                    self.list_view,
                    LVM_SETCOLUMNWIDTH,
                    Some(WPARAM(2)),
                    Some(LPARAM(sc(160) as isize)),
                );
            }

            place(self.status_label, 16, 438, 512, 22);
            place(self.apply_btn, 544, 434, 92, 30);
            place(self.cancel_btn, 644, 434, 92, 30);

            if !hdwp.0.is_null() {
                let _ = EndDeferWindowPos(hdwp);
            }
            let _ = InvalidateRect(Some(hwnd), None, true);
        }
    }

    fn refresh_preview(&mut self) {
        let mut opts = BatchRenameOptions {
            find_text: Self::read_edit(self.find_edit),
            replace_text: Self::read_edit(self.replace_edit),
            // SAFETY: Querying child checkbox states via `BM_GETCHECK`.
            use_regex: unsafe {
                SendMessageW(
                    self.regex_check,
                    BM_GETCHECK,
                    Some(WPARAM(0)),
                    Some(LPARAM(0)),
                )
                .0 as usize
                    == BST_CHECKED_VAL
            },
            // SAFETY: Querying child checkbox state via `BM_GETCHECK`.
            case_sensitive: unsafe {
                SendMessageW(
                    self.case_sens_check,
                    BM_GETCHECK,
                    Some(WPARAM(0)),
                    Some(LPARAM(0)),
                )
                .0 as usize
                    == BST_CHECKED_VAL
            },
            prefix: Self::read_edit(self.prefix_edit),
            suffix: Self::read_edit(self.suffix_edit),
            // SAFETY: Querying child checkbox state via `BM_GETCHECK`.
            add_counter: unsafe {
                SendMessageW(
                    self.counter_check,
                    BM_GETCHECK,
                    Some(WPARAM(0)),
                    Some(LPARAM(0)),
                )
                .0 as usize
                    == BST_CHECKED_VAL
            },
            start_number: Self::read_edit(self.start_edit)
                .trim()
                .parse::<i32>()
                .unwrap_or(1),
            step_number: {
                let raw = Self::read_edit(self.step_edit)
                    .trim()
                    .parse::<i32>()
                    .unwrap_or(1);
                if raw == 0 { 1 } else { raw }
            },
            zero_pad: Self::read_edit(self.pad_edit)
                .trim()
                .parse::<i32>()
                .unwrap_or(3)
                .clamp(1, 6),
            case_transform: {
                // SAFETY: Reading selected combobox index from `self.case_combo`.
                let idx = unsafe {
                    SendMessageW(
                        self.case_combo,
                        CB_GETCURSEL,
                        Some(WPARAM(0)),
                        Some(LPARAM(0)),
                    )
                    .0
                };
                match idx {
                    1 => BatchRenameCase::Lowercase,
                    2 => BatchRenameCase::Uppercase,
                    3 => BatchRenameCase::TitleCase,
                    _ => BatchRenameCase::Unchanged,
                }
            },
            new_extension: Self::read_edit(self.ext_edit),
        };
        if opts.step_number == 0 {
            opts.step_number = 1;
        }

        self.plan = compute_batch_rename_plan(
            &self.sources,
            &opts,
            |p| self.is_dir.get(p).copied().unwrap_or(false),
            |p| {
                let ext_w = to_wide_null(&extended_length_path(p));
                // SAFETY: `ext_w` is NUL-terminated UTF-16.
                unsafe { GetFileAttributesW(PCWSTR(ext_w.as_ptr())) != INVALID_FILE_ATTRIBUTES }
            },
        );

        let mut changed_count = 0usize;
        let mut error_count = 0usize;

        // SAFETY: Populating `SysListView32` preview rows via `LVM_*` messages.
        unsafe {
            let _ = SendMessageW(
                self.list_view,
                WM_SETREDRAW,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            );
            let _ = SendMessageW(
                self.list_view,
                LVM_DELETEALLITEMS,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            );
            for (idx, entry) in self.plan.iter().enumerate() {
                if entry.has_error {
                    error_count += 1;
                } else if entry.changed {
                    changed_count += 1;
                }
                let mut orig_w = to_wide_null(&entry.original_name);
                let mut item = LVITEMW {
                    mask: LVIF_TEXT,
                    iItem: idx as i32,
                    iSubItem: 0,
                    pszText: windows_core::PWSTR(orig_w.as_mut_ptr()),
                    ..Default::default()
                };
                let row = SendMessageW(
                    self.list_view,
                    LVM_INSERTITEMW,
                    Some(WPARAM(0)),
                    Some(LPARAM((&raw mut item) as isize)),
                )
                .0 as i32;

                let mut prop_w = to_wide_null(&entry.proposed_name);
                let mut sub1 = LVITEMW {
                    iSubItem: 1,
                    pszText: windows_core::PWSTR(prop_w.as_mut_ptr()),
                    ..Default::default()
                };
                let _ = SendMessageW(
                    self.list_view,
                    LVM_SETITEMTEXTW,
                    Some(WPARAM(row as usize)),
                    Some(LPARAM((&raw mut sub1) as isize)),
                );

                let status_str = if entry.has_error {
                    entry.error_reason.as_str()
                } else if entry.changed {
                    "Will rename"
                } else {
                    "Unchanged"
                };
                let mut status_w = to_wide_null(status_str);
                let mut sub2 = LVITEMW {
                    iSubItem: 2,
                    pszText: windows_core::PWSTR(status_w.as_mut_ptr()),
                    ..Default::default()
                };
                let _ = SendMessageW(
                    self.list_view,
                    LVM_SETITEMTEXTW,
                    Some(WPARAM(row as usize)),
                    Some(LPARAM((&raw mut sub2) as isize)),
                );
            }
            let _ = SendMessageW(
                self.list_view,
                WM_SETREDRAW,
                Some(WPARAM(1)),
                Some(LPARAM(0)),
            );
            let _ = InvalidateRect(Some(self.list_view), None, true);
        }

        let summary = if error_count > 0 {
            format!(
                "{} error{} \u{2022} resolve conflicts before renaming",
                error_count,
                if error_count == 1 { "" } else { "s" }
            )
        } else {
            format!(
                "{} of {} item{} will be renamed",
                changed_count,
                self.plan.len(),
                if self.plan.len() == 1 { "" } else { "s" }
            )
        };
        let summary_w = to_wide_null(&summary);
        // SAFETY: Updating status label text and enabling/disabling the Rename button.
        unsafe {
            let _ = SetWindowTextW(self.status_label, PCWSTR(summary_w.as_ptr()));
            let _ = EnableWindow(self.apply_btn, changed_count > 0 && error_count == 0);
        }
    }
}

fn create_child(
    parent: HWND,
    class: &str,
    text: &str,
    ex_style: u32,
    style: u32,
    id: usize,
) -> HWND {
    let cls_w = to_wide_null(class);
    let txt_w = to_wide_null(text);
    // SAFETY: Creating a child control inside `parent` dialog HWND.
    unsafe {
        CreateWindowExW(
            windows::Win32::UI::WindowsAndMessaging::WINDOW_EX_STYLE(ex_style),
            PCWSTR(cls_w.as_ptr()),
            PCWSTR(txt_w.as_ptr()),
            WINDOW_STYLE(style),
            0,
            0,
            10,
            10,
            Some(parent),
            Some(HMENU(id as *mut c_void)),
            None,
            None,
        )
        .unwrap_or_default()
    }
}

unsafe extern "system" fn batch_rename_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Accessing `DialogState` pointer stored in `GWLP_USERDATA` for the modal dialog lifetime.
    unsafe {
        let mut state_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut DialogState;
        if msg == WM_NCCREATE && lparam.0 != 0 {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            state_ptr = cs.lpCreateParams.cast::<DialogState>();
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
        }
        let Some(state) = state_ptr.as_mut() else {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        };

        match msg {
            WM_CREATE => {
                let st_style = WS_CHILD.0 | WS_VISIBLE.0;
                let ed_style = WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32;
                let chk_style = WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_AUTOCHECKBOX as u32;

                state.find_label = create_child(hwnd, "STATIC", "Find:", 0, st_style, 0);
                state.find_edit =
                    create_child(hwnd, "EDIT", "", WS_EX_CLIENTEDGE.0, ed_style, K_ID_FIND);
                state.replace_label = create_child(hwnd, "STATIC", "Replace:", 0, st_style, 0);
                state.replace_edit =
                    create_child(hwnd, "EDIT", "", WS_EX_CLIENTEDGE.0, ed_style, K_ID_REPLACE);
                state.regex_check = create_child(hwnd, "BUTTON", "Regex", 0, chk_style, K_ID_REGEX);
                state.case_sens_check =
                    create_child(hwnd, "BUTTON", "Match case", 0, chk_style, K_ID_CASE_SENS);

                state.prefix_label = create_child(hwnd, "STATIC", "Prefix:", 0, st_style, 0);
                state.prefix_edit =
                    create_child(hwnd, "EDIT", "", WS_EX_CLIENTEDGE.0, ed_style, K_ID_PREFIX);
                state.suffix_label = create_child(hwnd, "STATIC", "Suffix:", 0, st_style, 0);
                state.suffix_edit =
                    create_child(hwnd, "EDIT", "", WS_EX_CLIENTEDGE.0, ed_style, K_ID_SUFFIX);
                state.counter_check =
                    create_child(hwnd, "BUTTON", "Add counter", 0, chk_style, K_ID_COUNTER);

                state.case_label = create_child(hwnd, "STATIC", "Case:", 0, st_style, 0);
                state.case_combo = create_child(
                    hwnd,
                    "COMBOBOX",
                    "",
                    0,
                    WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | CBS_DROPDOWNLIST as u32,
                    K_ID_CASE_COMBO,
                );
                for opt in ["Unchanged", "lowercase", "UPPERCASE", "Title Case"] {
                    let ow = to_wide_null(opt);
                    let _ = SendMessageW(
                        state.case_combo,
                        CB_ADDSTRING,
                        Some(WPARAM(0)),
                        Some(LPARAM(ow.as_ptr() as isize)),
                    );
                }
                let _ = SendMessageW(
                    state.case_combo,
                    CB_SETCURSEL,
                    Some(WPARAM(0)),
                    Some(LPARAM(0)),
                );

                state.ext_label = create_child(hwnd, "STATIC", "Extension:", 0, st_style, 0);
                state.ext_edit = create_child(
                    hwnd,
                    "EDIT",
                    "",
                    WS_EX_CLIENTEDGE.0,
                    ed_style,
                    K_ID_EXT_EDIT,
                );
                state.start_label = create_child(hwnd, "STATIC", "Start:", 0, st_style, 0);
                state.start_edit = create_child(
                    hwnd,
                    "EDIT",
                    "1",
                    WS_EX_CLIENTEDGE.0,
                    ed_style,
                    K_ID_START_NUM,
                );
                state.step_label = create_child(hwnd, "STATIC", "Step:", 0, st_style, 0);
                state.step_edit = create_child(
                    hwnd,
                    "EDIT",
                    "1",
                    WS_EX_CLIENTEDGE.0,
                    ed_style,
                    K_ID_STEP_NUM,
                );
                state.pad_label = create_child(hwnd, "STATIC", "Pad:", 0, st_style, 0);
                state.pad_edit = create_child(
                    hwnd,
                    "EDIT",
                    "3",
                    WS_EX_CLIENTEDGE.0,
                    ed_style,
                    K_ID_PAD_NUM,
                );

                let lv_cls = WC_LISTVIEWW;
                let empty = to_wide_null("");
                state.list_view = CreateWindowExW(
                    Default::default(),
                    lv_cls,
                    PCWSTR(empty.as_ptr()),
                    WINDOW_STYLE(
                        WS_CHILD.0
                            | WS_VISIBLE.0
                            | WS_BORDER.0
                            | WS_TABSTOP.0
                            | LVS_REPORT
                            | LVS_SINGLESEL
                            | LVS_SHOWSELALWAYS,
                    ),
                    0,
                    0,
                    10,
                    10,
                    Some(hwnd),
                    Some(HMENU(K_ID_LIST as *mut c_void)),
                    None,
                    None,
                )
                .unwrap_or_default();
                if !state.list_view.0.is_null() {
                    let _ = SendMessageW(
                        state.list_view,
                        LVM_SETEXTENDEDLISTVIEWSTYLE,
                        Some(WPARAM(LVS_EX_FULLROWSELECT as usize)),
                        Some(LPARAM(LVS_EX_FULLROWSELECT as isize)),
                    );
                    for (idx, (title, w)) in
                        [("Original Name", 260), ("New Name", 280), ("Status", 160)]
                            .into_iter()
                            .enumerate()
                    {
                        let mut tw = to_wide_null(title);
                        let mut col = LVCOLUMNW {
                            mask: LVCF_TEXT | LVCF_WIDTH | LVCF_FMT,
                            fmt: LVCFMT_LEFT,
                            cx: w,
                            pszText: windows_core::PWSTR(tw.as_mut_ptr()),
                            ..Default::default()
                        };
                        let _ = SendMessageW(
                            state.list_view,
                            LVM_INSERTCOLUMNW,
                            Some(WPARAM(idx)),
                            Some(LPARAM((&raw mut col) as isize)),
                        );
                    }
                }

                state.status_label = create_child(hwnd, "STATIC", "", 0, st_style, K_ID_STATUS);
                state.apply_btn = create_child(
                    hwnd,
                    "BUTTON",
                    "Rename",
                    0,
                    WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_DEFPUSHBUTTON as u32,
                    K_ID_APPLY,
                );
                state.cancel_btn = create_child(
                    hwnd,
                    "BUTTON",
                    "Cancel",
                    0,
                    WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_PUSHBUTTON as u32,
                    K_ID_CANCEL,
                );

                state.dark_header = DarkStrip::for_list_header(state.list_view);
                state.apply_theme_resources(hwnd);
                state.layout_controls(hwnd);
                state.refresh_preview();
                LRESULT(0)
            }
            WM_COMMAND => {
                let mut id = wparam.0 & 0xFFFF;
                let code = ((wparam.0 >> 16) & 0xFFFF) as u32;
                if id == IDOK.0 as usize {
                    // Enter acts on Cancel if that has the focus, and otherwise on Rename.
                    id = if GetFocus() == state.cancel_btn {
                        K_ID_CANCEL
                    } else {
                        K_ID_APPLY
                    };
                }
                if id == K_ID_APPLY {
                    if state.preview_due {
                        let _ = KillTimer(Some(hwnd), K_PREVIEW_TIMER);
                        state.preview_due = false;
                        state.refresh_preview();
                    }
                    if !IsWindowEnabled(state.apply_btn).as_bool() {
                        return LRESULT(0);
                    }
                    state.result.clear();
                    for entry in &state.plan {
                        if !entry.has_error && entry.changed {
                            state
                                .result
                                .push((entry.source_path.clone(), entry.proposed_name.clone()));
                        }
                    }
                    state.confirmed = true;
                    let _ = DestroyWindow(hwnd);
                    return LRESULT(0);
                }
                if id == K_ID_CANCEL || id == IDCANCEL.0 as usize {
                    state.result.clear();
                    let _ = DestroyWindow(hwnd);
                    return LRESULT(0);
                }
                if code == EN_CHANGE
                    && SetTimer(Some(hwnd), K_PREVIEW_TIMER, K_PREVIEW_DELAY_MS, None) != 0
                {
                    state.preview_due = true;
                    return LRESULT(0);
                }
                if code == EN_CHANGE
                    || code == CBN_SELCHANGE
                    || id == K_ID_REGEX
                    || id == K_ID_CASE_SENS
                    || id == K_ID_COUNTER
                {
                    state.refresh_preview();
                    return LRESULT(0);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_TIMER if wparam.0 == K_PREVIEW_TIMER => {
                let _ = KillTimer(Some(hwnd), K_PREVIEW_TIMER);
                if state.preview_due {
                    state.preview_due = false;
                    state.refresh_preview();
                }
                LRESULT(0)
            }
            WM_DPICHANGED => {
                if lparam.0 != 0 {
                    let suggested = &*(lparam.0 as *const RECT);
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        suggested.left,
                        suggested.top,
                        suggested.right - suggested.left,
                        suggested.bottom - suggested.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                state.layout_controls(hwnd);
                LRESULT(0)
            }
            WM_THEMECHANGED | WM_SETTINGCHANGE => {
                state.apply_theme_resources(hwnd);
                LRESULT(0)
            }
            WM_ERASEBKGND if state.bg_brush.is_some() => {
                let brush = state.bg_brush.as_ref().map(OwnedHbrush::as_raw);
                erase_dialog_background(hwnd, wparam, brush.unwrap_or_default())
            }
            WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
                let hdc = HDC(wparam.0 as *mut c_void);
                let hc = system_high_contrast();
                let theme = get_ui_theme(state.dark_theme);
                SetTextColor(
                    hdc,
                    if hc {
                        COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOWTEXT))
                    } else {
                        to_colorref(theme.text)
                    },
                );
                SetBkColor(
                    hdc,
                    if hc {
                        COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOW))
                    } else {
                        to_colorref(theme.background)
                    },
                );
                state
                    .bg_brush
                    .as_ref()
                    .map_or(LRESULT(0), |b| LRESULT(b.as_raw().0 as isize))
            }
            WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
                let hdc = HDC(wparam.0 as *mut c_void);
                let hc = system_high_contrast();
                let theme = get_ui_theme(state.dark_theme);
                SetTextColor(
                    hdc,
                    if hc {
                        COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOWTEXT))
                    } else {
                        to_colorref(theme.text)
                    },
                );
                SetBkColor(
                    hdc,
                    if hc {
                        COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOW))
                    } else {
                        to_colorref(theme.surface_elevated)
                    },
                );
                state
                    .edit_brush
                    .as_ref()
                    .map_or(LRESULT(0), |b| LRESULT(b.as_raw().0 as isize))
            }
            WM_CLOSE => {
                state.result.clear();
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                state.dark_header = None;
                state.done = true;
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

/// Shows the interactive Batch Rename Win32 dialog and returns confirmed `(source_path, new_name)` pairs.
#[must_use]
pub fn show_batch_rename_dialog(
    owner: HWND,
    source_paths: &[String],
    dark_theme: bool,
) -> Vec<(String, String)> {
    if source_paths.is_empty() {
        return Vec::new();
    }
    let mut state = DialogState::new(source_paths.to_vec(), dark_theme);
    let dialog = create_batch_rename_window(owner, &mut state);
    if dialog.0.is_null() {
        return Vec::new();
    }

    // SAFETY: Running nested modal message loop while `owner` is disabled.
    unsafe {
        let _owner_guard = ModalOwnerGuard::new(owner);
        let _ = ShowWindow(dialog, SW_SHOW);
        let _ = SetForegroundWindow(dialog);
        let _ = SetFocus(Some(state.find_edit));
        let mut msg = MSG::default();
        while !state.done
            && IsWindow(Some(dialog)).as_bool()
            && GetMessageW(&mut msg, None, 0, 0).as_bool()
        {
            if !IsDialogMessageW(dialog, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    if state.confirmed {
        state.result
    } else {
        Vec::new()
    }
}

/// Creates the hidden dialog. It uses `state` until it is destroyed.
fn create_batch_rename_window(owner: HWND, state: &mut DialogState) -> HWND {
    let class_name = to_wide_null("FastFilesBatchRenameDialog");
    // SAFETY: Registering the Batch Rename dialog window class once.
    let instance: HINSTANCE = unsafe { GetModuleHandleW(None).unwrap_or_default().into() };
    // SAFETY: Loading standard arrow cursor from system resources.
    let arrow_cursor = unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() };
    let wc = WNDCLASSW {
        lpfnWndProc: Some(batch_rename_wnd_proc),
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
    let width = sc(768);
    let height = sc(516);
    let mut owner_rect = RECT::default();
    // SAFETY: Reading owner rectangle for dialog centering.
    unsafe {
        let _ = GetWindowRect(owner, &mut owner_rect);
    }
    let x = owner_rect.left + ((owner_rect.right - owner_rect.left) - width) / 2;
    let y = owner_rect.top + ((owner_rect.bottom - owner_rect.top) - height) / 2;

    let title = to_wide_null("Batch Rename");
    // SAFETY: The caller keeps `state` alive until the modal loop terminates.
    unsafe {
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
            Some((state as *mut DialogState).cast::<c_void>()),
        )
        .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enter_renames_by_the_text_typed_last_unless_cancel_has_the_focus() {
        let dir = std::env::temp_dir().join(format!("ff_batch_enter_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let file = dir.join("a.txt");
        std::fs::write(&file, b"x").expect("file");
        let file = file.to_string_lossy().into_owned();
        for cancel_focused in [false, true] {
            let mut state = Box::new(DialogState::new(vec![file.clone()], true));
            let state_ptr = &raw mut *state;
            // SAFETY: `state` outlives the window, and the messages run on this thread.
            unsafe {
                let dialog = create_batch_rename_window(HWND::default(), &mut *state_ptr);
                assert!(!dialog.0.is_null());
                let enter = || {
                    let _ = SendMessageW(
                        dialog,
                        WM_COMMAND,
                        Some(WPARAM(IDOK.0 as usize)),
                        Some(LPARAM(0)),
                    );
                };
                enter();
                assert!(IsWindow(Some(dialog)).as_bool(), "nothing to rename yet");
                let prefix = to_wide_null("new_");
                let _ = SetWindowTextW((*state_ptr).prefix_edit, PCWSTR(prefix.as_ptr()));
                if cancel_focused {
                    let _ = SetFocus(Some((*state_ptr).cancel_btn));
                    if GetFocus() != (*state_ptr).cancel_btn {
                        let _ = DestroyWindow(dialog);
                        continue; // This session gives no window the focus.
                    }
                }
                enter();
                assert!(!IsWindow(Some(dialog)).as_bool());
            }
            assert_eq!(state.confirmed, !cancel_focused);
            let expected = if cancel_focused {
                Vec::new()
            } else {
                vec![(file.clone(), "new_a.txt".to_owned())]
            };
            assert_eq!(state.result, expected);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
