//! Dark painting that Windows does not provide for dialogs, tab strips and list headers.

use std::ffi::c_void;

use ff_ui_core::ui_theme::get_ui_theme;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE,
    DT_VCENTER, DrawFocusRect, DrawTextW, EndPaint, FillRect, HBRUSH, HDC, HGDIOBJ, InvalidateRect,
    PAINTSTRUCT, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::UI::Controls::{
    HDI_TEXT, HDITEMW, HDM_GETITEMCOUNT, HDM_GETITEMRECT, HDM_GETITEMW, LVM_GETHEADER, TCIF_TEXT,
    TCITEMW, TCM_GETCURSEL, TCM_GETITEMCOUNT, TCM_GETITEMRECT, TCM_GETITEMW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::GetFocus;
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, SendMessageW, WM_ERASEBKGND, WM_GETFONT, WM_KILLFOCUS, WM_PAINT, WM_PRINTCLIENT,
    WM_SETFOCUS,
};
use windows_core::PWSTR;

use crate::guards::{OwnedHbrush, SubclassGuard};
use crate::ui_style::{system_high_contrast, to_colorref};

const K_DARK_STRIP_SUBCLASS_ID: usize = 0x5442;
const K_MAX_LABEL: usize = 64;
const K_HEADER_TEXT_INSET: i32 = 6;

/// Answers `WM_ERASEBKGND` for a dialog whose class brush does not follow the theme.
/// `WM_CTLCOLORDLG` does not do that: only the dialog manager's own window class sends it.
#[must_use]
pub fn erase_dialog_background(dialog: HWND, wparam: WPARAM, brush: HBRUSH) -> LRESULT {
    let mut client = RECT::default();
    // SAFETY: `wparam` is the device context of the erase message that is being answered.
    unsafe {
        let _ = GetClientRect(dialog, &raw mut client);
        FillRect(HDC(wparam.0 as *mut c_void), &raw const client, brush);
    }
    LRESULT(1)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StripKind {
    Tabs,
    ListHeader,
}

struct StripState {
    kind: StripKind,
    dark: bool,
}

/// Paints a tab strip or a list header in the dark theme, which the system controls cannot do.
pub struct DarkStrip {
    strip: HWND,
    guard: SubclassGuard<StripState>,
}

impl DarkStrip {
    #[must_use]
    pub fn for_tabs(tabs: HWND) -> Option<Self> {
        Self::attach(tabs, StripKind::Tabs)
    }

    #[must_use]
    pub fn for_list_header(list: HWND) -> Option<Self> {
        // SAFETY: Asks a list view of this thread for its header window.
        let header = unsafe { SendMessageW(list, LVM_GETHEADER, None, None) };
        Self::attach(HWND(header.0 as *mut c_void), StripKind::ListHeader)
    }

    fn attach(strip: HWND, kind: StripKind) -> Option<Self> {
        let state = StripState { kind, dark: false };
        let guard = SubclassGuard::attach(strip, K_DARK_STRIP_SUBCLASS_ID, state, strip_proc)?;
        Some(Self { strip, guard })
    }

    pub fn set_dark(&mut self, dark: bool) {
        if let Some(state) = self.guard.state_mut() {
            state.dark = dark;
            // SAFETY: The guard is attached, so the control still exists.
            unsafe {
                let _ = InvalidateRect(Some(self.strip), None, true);
            }
        }
    }
}

fn strip_proc(
    strip: HWND,
    message: u32,
    wparam: WPARAM,
    _lparam: LPARAM,
    state: &mut StripState,
) -> Option<LRESULT> {
    if !state.dark || system_high_contrast() {
        return None;
    }
    match message {
        WM_ERASEBKGND => Some(LRESULT(1)),
        WM_PAINT => {
            let mut paint = PAINTSTRUCT::default();
            // SAFETY: Answers `WM_PAINT` for `strip` with a matching begin and end.
            unsafe {
                let dc = BeginPaint(strip, &raw mut paint);
                paint_strip(strip, dc, state.kind);
                let _ = EndPaint(strip, &raw const paint);
            }
            Some(LRESULT(0))
        }
        WM_PRINTCLIENT => {
            paint_strip(strip, HDC(wparam.0 as *mut c_void), state.kind);
            Some(LRESULT(0))
        }
        WM_SETFOCUS | WM_KILLFOCUS => {
            // SAFETY: Repaints the focus mark of a live window.
            unsafe {
                let _ = InvalidateRect(Some(strip), None, false);
            }
            None
        }
        _ => None,
    }
}

fn paint_strip(strip: HWND, dc: HDC, kind: StripKind) {
    let theme = get_ui_theme(true);
    let is_tabs = kind == StripKind::Tabs;
    let (count_message, rect_message, base) = if is_tabs {
        (TCM_GETITEMCOUNT, TCM_GETITEMRECT, theme.background)
    } else {
        (HDM_GETITEMCOUNT, HDM_GETITEMRECT, theme.surface_elevated)
    };
    // GDI ignores alpha, so the translucent divider colours of the theme cannot be used here.
    let line_color = theme.border;
    let mut client = RECT::default();
    // SAFETY: `strip` is a live control of `kind` on this thread, `dc` is valid for this paint, and
    // every pointer below refers to a local that outlives its call.
    unsafe {
        let fill = |rect: RECT, color| {
            if let Some(brush) = OwnedHbrush::from_raw(CreateSolidBrush(to_colorref(color))) {
                FillRect(dc, &raw const rect, brush.as_raw());
            }
        };
        let _ = GetClientRect(strip, &raw mut client);
        fill(client, base);
        let line = RECT {
            top: client.bottom - 1,
            ..client
        };
        fill(line, line_color);

        let query = |message| SendMessageW(strip, message, None, None).0;
        let selected = if is_tabs { query(TCM_GETCURSEL) } else { -1 };
        let font = query(WM_GETFONT);
        let old_font = (font != 0).then(|| SelectObject(dc, HGDIOBJ(font as *mut c_void)));
        SetBkMode(dc, TRANSPARENT);
        for index in 0..query(count_message) {
            let mut rect = RECT::default();
            let rect_param = LPARAM((&raw mut rect) as isize);
            SendMessageW(
                strip,
                rect_message,
                Some(WPARAM(index as usize)),
                Some(rect_param),
            );
            let mut label = [0u16; K_MAX_LABEL];
            read_label(strip, kind, index as usize, &mut label);
            let length = label.iter().position(|&c| c == 0).unwrap_or(label.len());

            let is_selected = index == selected;
            if is_selected {
                fill(rect, theme.surface_elevated);
                let mark = RECT {
                    top: rect.bottom - 2,
                    ..rect
                };
                fill(mark, theme.accent);
            }
            if !is_tabs {
                let divider = RECT {
                    left: rect.right - 1,
                    ..rect
                };
                fill(divider, line_color);
            }
            let color = if is_selected || !is_tabs {
                theme.text
            } else {
                theme.text_secondary
            };
            SetTextColor(dc, to_colorref(color));
            let mut text = rect;
            let align = if is_tabs {
                DT_CENTER
            } else {
                text.left += K_HEADER_TEXT_INSET;
                text.right -= K_HEADER_TEXT_INSET;
                DT_LEFT
            };
            let format = align | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX;
            DrawTextW(dc, &mut label[..length], &raw mut text, format);
            if is_selected && GetFocus() == strip {
                let focus = RECT {
                    left: rect.left + 2,
                    top: rect.top + 2,
                    right: rect.right - 2,
                    bottom: rect.bottom - 3,
                };
                let _ = DrawFocusRect(dc, &raw const focus);
            }
        }
        if let Some(old) = old_font {
            SelectObject(dc, old);
        }
    }
}

fn read_label(strip: HWND, kind: StripKind, index: usize, label: &mut [u16; K_MAX_LABEL]) {
    let text = PWSTR(label.as_mut_ptr());
    let capacity = label.len() as i32;
    let index = Some(WPARAM(index));
    // SAFETY: Each structure matches its control's message, and `label` holds `capacity` units.
    unsafe {
        match kind {
            StripKind::Tabs => {
                let mut item = TCITEMW {
                    mask: TCIF_TEXT,
                    pszText: text,
                    cchTextMax: capacity,
                    ..Default::default()
                };
                let param = LPARAM((&raw mut item) as isize);
                SendMessageW(strip, TCM_GETITEMW, index, Some(param));
            }
            StripKind::ListHeader => {
                let mut item = HDITEMW {
                    mask: HDI_TEXT,
                    pszText: text,
                    cchTextMax: capacity,
                    ..Default::default()
                };
                let param = LPARAM((&raw mut item) as isize);
                SendMessageW(strip, HDM_GETITEMW, index, Some(param));
            }
        }
    }
}
