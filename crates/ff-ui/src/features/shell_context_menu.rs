//! Native Explorer `IContextMenu` / `IContextMenu2` / `IContextMenu3` popup host
//! using RAII `SubclassGuard` (`ShellContextMenu.*`).

use std::ffi::c_void;
use std::path::Path;

use ff_protocol::windows_path::windows_path_equal;
use ff_ui_win32::extended_path::strip_extended_length_prefix;
use ff_ui_win32::guards::{OwnedHmenu, SubclassGuard};
use ff_ui_win32::util::to_wide_null;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_SHIFT};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    CMF_EXTENDEDVERBS, CMF_NORMAL, CMIC_MASK_PTINVOKE, CMINVOKECOMMANDINFO, CMINVOKECOMMANDINFOEX,
    IContextMenu, IContextMenu2, IContextMenu3, IShellFolder, SHBindToParent, SHParseDisplayName,
};
const K_CMIC_MASK_UNICODE: u32 = 0x0000_4000;
use windows::Win32::UI::WindowsAndMessaging::{
    CreatePopupMenu, SW_SHOWNORMAL, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx,
    WM_DRAWITEM, WM_INITMENUPOPUP, WM_MEASUREITEM,
};
use windows_core::{Interface, PCSTR, PCWSTR};

use crate::features::quick_actions::refuse_name_windows_would_change;

const K_SHELL_CMD_FIRST: u32 = 1;
const K_SHELL_CMD_LAST: u32 = 0x7FFF;
const K_SHELL_MENU_SUBCLASS_ID: usize = 0x4653_4D31; // 'FSM1'

/// Facade struct exported as `ShellContextMenu`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ShellContextMenu;

impl ShellContextMenu {
    pub fn show(owner: HWND, paths: &[String], pt: POINT) -> bool {
        show_native_shell_context_menu(owner, paths, pt)
    }
}

struct OwnedPidl(*mut ITEMIDLIST);

impl Drop for OwnedPidl {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `SHParseDisplayName` (`CoTaskMemAlloc`).
            unsafe {
                CoTaskMemFree(Some(self.0.cast::<c_void>()));
            }
        }
    }
}

struct MenuSubclassState {
    menu2: Option<IContextMenu2>,
    menu3: Option<IContextMenu3>,
}

fn shell_menu_subclass_proc(
    _hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    state: &mut MenuSubclassState,
) -> Option<LRESULT> {
    if let Some(menu3) = state.menu3.as_ref() {
        let mut lr = LRESULT(0);
        // SAFETY: Forwarding menu messages to `IContextMenu3::HandleMenuMsg2` while menu is open.
        if unsafe { menu3.HandleMenuMsg2(msg, wparam, lparam, Some(&raw mut lr)) }.is_ok() {
            return Some(lr);
        }
    } else if let Some(menu2) = state.menu2.as_ref()
        && (msg == WM_INITMENUPOPUP || msg == WM_DRAWITEM || msg == WM_MEASUREITEM)
    {
        // SAFETY: Forwarding owner-draw/init menu messages to `IContextMenu2::HandleMenuMsg`.
        if unsafe { menu2.HandleMenuMsg(msg, wparam, lparam).is_ok() } {
            return Some(LRESULT(if msg == WM_INITMENUPOPUP { 0 } else { 1 }));
        }
    }
    None
}

/// Shows the native Windows Explorer context menu for `paths` (all sharing the same parent
/// folder) at screen coordinates `pt`. Returns `true` when the menu was displayed.
pub fn show_native_shell_context_menu(owner: HWND, paths: &[String], pt: POINT) -> bool {
    if owner.0.is_null()
        || paths.is_empty()
        || paths
            .iter()
            .any(|path| refuse_name_windows_would_change(owner, path))
    {
        return false;
    }

    let mut parsed: Vec<(OwnedPidl, String)> = Vec::with_capacity(paths.len());
    for raw in paths {
        let clean = strip_extended_length_prefix(raw);
        let wide = to_wide_null(&clean);
        let mut pidl = std::ptr::null_mut();
        // SAFETY: `SHParseDisplayName` writes an owned absolute PIDL into `pidl`.
        let ok = unsafe {
            SHParseDisplayName(PCWSTR(wide.as_ptr()), None, &raw mut pidl, 0, None).is_ok()
                && !pidl.is_null()
        };
        if ok {
            parsed.push((OwnedPidl(pidl), clean));
        }
    }
    if parsed.is_empty() {
        return false;
    }

    let mut parent_folder: Option<IShellFolder> = None;
    let mut child_pidls: Vec<*const ITEMIDLIST> = Vec::with_capacity(parsed.len());
    let mut first_parent = String::new();

    for (pidl, path_str) in &parsed {
        let mut child: *mut ITEMIDLIST = std::ptr::null_mut();
        // SAFETY: `pidl.0` is a valid absolute PIDL; `child` points inside `pidl.0`.
        let folder_res: windows_core::Result<IShellFolder> =
            unsafe { SHBindToParent(pidl.0, Some(&raw mut child)) };
        let Ok(folder) = folder_res else {
            continue;
        };
        if child.is_null() {
            continue;
        }
        let parent_str = Path::new(path_str)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        if parent_folder.is_none() {
            parent_folder = Some(folder);
            first_parent = parent_str;
            child_pidls.push(child.cast_const());
        } else if windows_path_equal(&first_parent, &parent_str) {
            child_pidls.push(child.cast_const());
        }
    }

    let Some(parent_folder) = parent_folder else {
        return false;
    };
    if child_pidls.is_empty() {
        return false;
    }

    // SAFETY: Requesting `IContextMenu` from `IShellFolder::GetUIObjectOf` for child PIDLs.
    let ctx_menu: IContextMenu =
        match unsafe { parent_folder.GetUIObjectOf(owner, &child_pidls, None) } {
            Ok(m) => m,
            Err(_) => return false,
        };

    // SAFETY: Creating a popup `HMENU` wrapped in `OwnedHmenu` RAII guard.
    let Some(hmenu) = OwnedHmenu::from_raw(unsafe { CreatePopupMenu().unwrap_or_default() }) else {
        return false;
    };

    // SAFETY: Checking `VK_SHIFT` state for extended shell verbs (`CMF_EXTENDEDVERBS`).
    let shift_down = unsafe { (GetKeyState(i32::from(VK_SHIFT.0)) as u16 & 0x8000) != 0 };
    let flags = CMF_NORMAL | if shift_down { CMF_EXTENDEDVERBS } else { 0 };

    // SAFETY: Populating `hmenu` via `IContextMenu::QueryContextMenu`.
    if unsafe {
        ctx_menu.QueryContextMenu(
            hmenu.as_raw(),
            0,
            K_SHELL_CMD_FIRST,
            K_SHELL_CMD_LAST,
            flags,
        )
    }
    .is_err()
    {
        return false;
    }

    let menu2 = ctx_menu.cast::<IContextMenu2>().ok();
    let menu3 = ctx_menu.cast::<IContextMenu3>().ok();
    let subclass_guard = SubclassGuard::attach(
        owner,
        K_SHELL_MENU_SUBCLASS_ID,
        MenuSubclassState { menu2, menu3 },
        shell_menu_subclass_proc,
    );

    // SAFETY: Showing blocking context menu at screen `pt` and returning selected command ID.
    let cmd = unsafe {
        TrackPopupMenuEx(
            hmenu.as_raw(),
            (TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY).0,
            pt.x,
            pt.y,
            owner,
            None,
        )
        .0 as u32
    };

    drop(subclass_guard);

    if (K_SHELL_CMD_FIRST..=K_SHELL_CMD_LAST).contains(&cmd) {
        let verb_offset = (cmd - K_SHELL_CMD_FIRST) as usize;
        let ici = CMINVOKECOMMANDINFOEX {
            cbSize: std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32,
            fMask: K_CMIC_MASK_UNICODE | CMIC_MASK_PTINVOKE,
            hwnd: owner,
            lpVerb: PCSTR(verb_offset as *const u8),
            lpVerbW: PCWSTR(verb_offset as *const u16),
            nShow: SW_SHOWNORMAL.0,
            ptInvoke: pt,
            ..Default::default()
        };
        // SAFETY: `CMINVOKECOMMANDINFOEX` begins with `CMINVOKECOMMANDINFO` layout and `cbSize` identifies it.
        unsafe {
            let _ = ctx_menu.InvokeCommand((&raw const ici).cast::<CMINVOKECOMMANDINFO>());
        }
    }

    true
}
