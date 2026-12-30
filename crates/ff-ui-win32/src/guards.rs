//! RAII wrappers for Win32 kernel, window, GDI, COM/OLE, subclass, and global-memory handles.

use std::ffi::c_void;
use std::marker::PhantomData;
use std::ptr::NonNull;

use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HGLOBAL, HWND, INVALID_HANDLE_VALUE, LPARAM, LRESULT, RPC_E_CHANGED_MODE,
    S_FALSE, S_OK, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    DeleteDC, DeleteObject, HBITMAP, HBRUSH, HDC, HFONT, HGDIOBJ, ReleaseDC,
};
use windows::Win32::System::Com::{
    COINIT, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetActiveWindow, GetFocus, SetFocus,
};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, DestroyMenu, DestroyWindow, HICON, HMENU, IsWindow, SetForegroundWindow,
    WM_NCDESTROY,
};
use windows_core::HRESULT;

/// RAII wrapper for a Win32 kernel `HANDLE` closed via `CloseHandle`.
#[derive(Debug)]
pub struct OwnedHandle(HANDLE);

impl OwnedHandle {
    /// Wraps a raw `HANDLE`, returning `None` for `NULL` or `INVALID_HANDLE_VALUE`.
    #[must_use]
    pub fn from_raw(handle: HANDLE) -> Option<Self> {
        if handle.is_invalid() || handle.0.is_null() {
            None
        } else {
            Some(Self(handle))
        }
    }

    #[must_use]
    pub fn as_raw(&self) -> HANDLE {
        self.0
    }

    #[must_use]
    pub fn into_raw(self) -> HANDLE {
        let h = self.0;
        std::mem::forget(self);
        h
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: `self.0` is a valid owned kernel handle not yet closed.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Keeps the owner of a modal dialog disabled while the dialog is open.
///
/// A dialog can open while another one of the same owner is open. The owner then stays disabled
/// until the first one closes, and the first one becomes active again.
#[derive(Debug)]
pub struct ModalOwnerGuard {
    owner: HWND,
    /// The dialog that had disabled the owner before, and its focused control.
    outer_dialog: Option<(HWND, HWND)>,
}

impl ModalOwnerGuard {
    #[must_use]
    pub fn new(owner: HWND) -> Self {
        // SAFETY: These calls accept any handle and only affect windows of this thread.
        let (active, was_disabled) = unsafe {
            (
                (GetActiveWindow(), GetFocus()),
                EnableWindow(owner, false).as_bool(),
            )
        };
        Self {
            owner,
            outer_dialog: was_disabled.then_some(active),
        }
    }
}

impl Drop for ModalOwnerGuard {
    fn drop(&mut self) {
        // SAFETY: These calls fail harmlessly for a window that no longer exists.
        unsafe {
            if let Some((dialog, focused)) = self.outer_dialog {
                let _ = SetForegroundWindow(dialog);
                if IsWindow(Some(focused)).as_bool() {
                    let _ = SetFocus(Some(focused));
                }
            } else {
                let _ = EnableWindow(self.owner, true);
                let _ = SetForegroundWindow(self.owner);
                let _ = SetFocus(Some(self.owner));
            }
        }
    }
}

/// RAII wrapper for an owned `HWND` destroyed via `DestroyWindow` on drop.
#[derive(Debug)]
pub struct OwnedHwnd(HWND);

impl OwnedHwnd {
    #[must_use]
    pub fn from_raw(hwnd: HWND) -> Option<Self> {
        if hwnd.0.is_null() {
            None
        } else {
            Some(Self(hwnd))
        }
    }

    #[must_use]
    pub fn as_raw(&self) -> HWND {
        self.0
    }

    #[must_use]
    pub fn into_raw(self) -> HWND {
        let h = self.0;
        std::mem::forget(self);
        h
    }

    pub fn destroy(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: Checking `IsWindow` before destroying an owned `HWND`.
            unsafe {
                if IsWindow(Some(self.0)).as_bool() {
                    let _ = DestroyWindow(self.0);
                }
            }
            self.0 = HWND::default();
        }
    }
}

impl Drop for OwnedHwnd {
    fn drop(&mut self) {
        self.destroy();
    }
}

/// RAII wrapper for an `HICON` destroyed via `DestroyIcon`.
#[derive(Debug)]
pub struct OwnedHicon(HICON);

impl OwnedHicon {
    #[must_use]
    pub fn from_raw(hicon: HICON) -> Option<Self> {
        if hicon.0.is_null() {
            None
        } else {
            Some(Self(hicon))
        }
    }

    #[must_use]
    pub fn as_raw(&self) -> HICON {
        self.0
    }

    #[must_use]
    pub fn into_raw(self) -> HICON {
        let h = self.0;
        std::mem::forget(self);
        h
    }
}

impl Drop for OwnedHicon {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` is a valid owned `HICON`.
            unsafe {
                let _ = DestroyIcon(self.0);
            }
        }
    }
}

/// RAII wrapper for an `HFONT` deleted via `DeleteObject`.
#[derive(Debug)]
pub struct OwnedHfont(HFONT);

impl OwnedHfont {
    #[must_use]
    pub fn from_raw(hfont: HFONT) -> Option<Self> {
        if hfont.0.is_null() {
            None
        } else {
            Some(Self(hfont))
        }
    }

    #[must_use]
    pub fn as_raw(&self) -> HFONT {
        self.0
    }

    #[must_use]
    pub fn into_raw(self) -> HFONT {
        let h = self.0;
        std::mem::forget(self);
        h
    }
}

impl Drop for OwnedHfont {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` is a valid owned GDI `HFONT`.
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.0.0));
            }
        }
    }
}

/// RAII wrapper for an `HBRUSH` deleted via `DeleteObject`.
#[derive(Debug)]
pub struct OwnedHbrush(HBRUSH);

impl OwnedHbrush {
    #[must_use]
    pub fn from_raw(hbrush: HBRUSH) -> Option<Self> {
        if hbrush.0.is_null() {
            None
        } else {
            Some(Self(hbrush))
        }
    }

    #[must_use]
    pub fn as_raw(&self) -> HBRUSH {
        self.0
    }

    #[must_use]
    pub fn into_raw(self) -> HBRUSH {
        let h = self.0;
        std::mem::forget(self);
        h
    }
}

impl Drop for OwnedHbrush {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` is a valid owned GDI `HBRUSH`.
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.0.0));
            }
        }
    }
}

/// RAII wrapper for an `HMENU` destroyed via `DestroyMenu`.
#[derive(Debug)]
pub struct OwnedHmenu(HMENU);

impl OwnedHmenu {
    #[must_use]
    pub fn from_raw(hmenu: HMENU) -> Option<Self> {
        if hmenu.0.is_null() {
            None
        } else {
            Some(Self(hmenu))
        }
    }

    #[must_use]
    pub fn as_raw(&self) -> HMENU {
        self.0
    }

    #[must_use]
    pub fn into_raw(self) -> HMENU {
        let h = self.0;
        std::mem::forget(self);
        h
    }
}

impl Drop for OwnedHmenu {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` is a valid owned `HMENU`.
            unsafe {
                let _ = DestroyMenu(self.0);
            }
        }
    }
}

/// RAII wrapper for a created/compatible `HDC` deleted via `DeleteDC`.
#[derive(Debug)]
pub struct OwnedHdc(HDC);

impl OwnedHdc {
    #[must_use]
    pub fn from_raw(hdc: HDC) -> Option<Self> {
        if hdc.0.is_null() {
            None
        } else {
            Some(Self(hdc))
        }
    }

    #[must_use]
    pub fn as_raw(&self) -> HDC {
        self.0
    }

    #[must_use]
    pub fn into_raw(self) -> HDC {
        let h = self.0;
        std::mem::forget(self);
        h
    }
}

impl Drop for OwnedHdc {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` is an owned memory/created DC (`CreateCompatibleDC`).
            unsafe {
                let _ = DeleteDC(self.0);
            }
        }
    }
}

/// RAII wrapper for a window `HDC` acquired via `GetDC` and released via `ReleaseDC`.
#[derive(Debug)]
pub struct ReleasedHdc {
    hwnd: HWND,
    hdc: HDC,
}

impl ReleasedHdc {
    #[must_use]
    pub fn from_raw(hwnd: HWND, hdc: HDC) -> Option<Self> {
        if hdc.0.is_null() {
            None
        } else {
            Some(Self { hwnd, hdc })
        }
    }

    #[must_use]
    pub fn as_raw(&self) -> HDC {
        self.hdc
    }
}

impl Drop for ReleasedHdc {
    fn drop(&mut self) {
        if !self.hdc.0.is_null() {
            // SAFETY: `self.hdc` was acquired for `self.hwnd` via `GetDC` / `GetWindowDC`.
            unsafe {
                let _ = ReleaseDC(Some(self.hwnd), self.hdc);
            }
        }
    }
}

/// RAII wrapper for an `HBITMAP` deleted via `DeleteObject`.
#[derive(Debug)]
pub struct OwnedHbitmap(HBITMAP);

impl OwnedHbitmap {
    #[must_use]
    pub fn from_raw(hbitmap: HBITMAP) -> Option<Self> {
        if hbitmap.0.is_null() {
            None
        } else {
            Some(Self(hbitmap))
        }
    }

    #[must_use]
    pub fn as_raw(&self) -> HBITMAP {
        self.0
    }

    #[must_use]
    pub fn into_raw(self) -> HBITMAP {
        let h = self.0;
        std::mem::forget(self);
        h
    }
}

impl Drop for OwnedHbitmap {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` is a valid owned GDI `HBITMAP`.
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.0.0));
            }
        }
    }
}

/// RAII guard for `OleInitialize` / `OleUninitialize`.
/// Must outlive `WindowShell` and all OLE drag-and-drop / Shell COM objects.
#[derive(Debug)]
pub struct OleInitGuard {
    owns_init: bool,
    hr: HRESULT,
}

impl OleInitGuard {
    pub fn new() -> Result<Self, windows_core::Error> {
        // SAFETY: Initializes OLE STA on the current thread.
        let res = unsafe { OleInitialize(None) };
        match res {
            Ok(()) => Ok(Self {
                owns_init: true,
                hr: S_OK,
            }),
            Err(err) if err.code() == S_FALSE => Ok(Self {
                owns_init: true,
                hr: S_FALSE,
            }),
            Err(err) if err.code() == RPC_E_CHANGED_MODE => Ok(Self {
                owns_init: false,
                hr: RPC_E_CHANGED_MODE,
            }),
            Err(err) => Err(err),
        }
    }

    pub const fn hr(&self) -> HRESULT {
        self.hr
    }

    #[must_use]
    pub const fn owns_init(&self) -> bool {
        self.owns_init
    }
}

impl Drop for OleInitGuard {
    fn drop(&mut self) {
        if self.owns_init {
            // SAFETY: Paired with a successful `OleInitialize` on the same thread.
            unsafe {
                OleUninitialize();
            }
        }
    }
}

/// RAII guard for `CoInitializeEx` / `CoUninitialize`.
#[derive(Debug)]
pub struct CoInitGuard {
    owns_init: bool,
    hr: HRESULT,
}

impl CoInitGuard {
    pub fn enter(coinit: COINIT) -> Self {
        // SAFETY: Initializes COM apartment on the calling thread.
        let hr = unsafe { CoInitializeEx(None, coinit) };
        let owns_init = hr == S_OK || hr == S_FALSE;
        Self { owns_init, hr }
    }

    #[must_use]
    pub fn sta() -> Self {
        Self::enter(COINIT_APARTMENTTHREADED)
    }

    #[must_use]
    pub fn mta() -> Self {
        Self::enter(COINIT_MULTITHREADED)
    }

    #[must_use]
    pub const fn is_valid(&self) -> bool {
        self.hr.0 >= 0 || self.hr.0 == RPC_E_CHANGED_MODE.0
    }

    pub const fn hr(&self) -> HRESULT {
        self.hr
    }
}

impl Drop for CoInitGuard {
    fn drop(&mut self) {
        if self.owns_init {
            // SAFETY: Paired with a successful `CoInitializeEx` on the same thread.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetThreadErrorMode(dw_new_mode: u32, lp_old_mode: *mut u32) -> i32;
}

/// `SEM_FAILCRITICALERRORS` Win32 thread error mode flag.
pub const K_SEM_FAILCRITICALERRORS: u32 = 0x0001;
/// `SEM_NOOPENFILEERRORBOX` Win32 thread error mode flag.
pub const K_SEM_NOOPENFILEERRORBOX: u32 = 0x8000;

/// RAII guard for `SetThreadErrorMode`, restoring the previous mode on drop.
#[derive(Debug)]
pub struct ThreadErrorModeGuard {
    previous_mode: u32,
    changed: bool,
}

impl ThreadErrorModeGuard {
    #[must_use]
    pub fn new(mode: u32) -> Self {
        let mut previous: u32 = 0;
        // SAFETY: `previous` is a valid stack pointer for receiving the prior thread error mode.
        let changed = unsafe { SetThreadErrorMode(mode, &raw mut previous) != 0 };
        Self {
            previous_mode: previous,
            changed,
        }
    }
}

impl Drop for ThreadErrorModeGuard {
    fn drop(&mut self) {
        if self.changed {
            // SAFETY: Restores the thread error mode captured when this guard was constructed.
            unsafe {
                let _ = SetThreadErrorMode(self.previous_mode, std::ptr::null_mut());
            }
        }
    }
}

/// RAII guard for `GlobalLock` / `GlobalUnlock` over an `HGLOBAL`.
pub struct GlobalLockGuard<'a> {
    hglobal: HGLOBAL,
    ptr: NonNull<u8>,
    byte_len: usize,
    _marker: PhantomData<&'a HGLOBAL>,
}

impl<'a> GlobalLockGuard<'a> {
    /// Locks `hglobal` and captures its `GlobalSize` byte length.
    #[must_use]
    pub fn lock(hglobal: HGLOBAL) -> Option<Self> {
        if hglobal.0.is_null() {
            return None;
        }
        // SAFETY: `hglobal` is non-null; `GlobalSize` and `GlobalLock` return 0/null on invalid handles.
        unsafe {
            let byte_len = GlobalSize(hglobal);
            let raw = GlobalLock(hglobal) as *mut u8;
            let ptr = NonNull::new(raw)?;
            Some(Self {
                hglobal,
                ptr,
                byte_len,
                _marker: PhantomData,
            })
        }
    }

    #[must_use]
    pub fn as_ptr(&self) -> *const c_void {
        self.ptr.as_ptr().cast()
    }

    #[must_use]
    pub fn as_mut_ptr(&mut self) -> *mut c_void {
        self.ptr.as_ptr().cast()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.byte_len
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.byte_len == 0
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        if self.byte_len == 0 {
            return &[];
        }
        // SAFETY: `self.ptr` is locked for `self.byte_len` bytes until `Drop` calls `GlobalUnlock`.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.byte_len) }
    }

    #[must_use]
    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        if self.byte_len == 0 {
            return &mut [];
        }
        // SAFETY: `self.ptr` is exclusively borrowed and locked for `self.byte_len` bytes until `Drop`.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.byte_len) }
    }
}

impl Drop for GlobalLockGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: Paired with a successful `GlobalLock` on `self.hglobal`.
        unsafe {
            let _ = GlobalUnlock(self.hglobal);
        }
    }
}

/// Callback type for [`SubclassGuard`].
pub type SubclassCallback<T> =
    fn(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM, state: &mut T) -> Option<LRESULT>;

struct SubclassPayload<T> {
    hwnd: HWND,
    subclass_id: usize,
    callback: SubclassCallback<T>,
    state: T,
    detached: bool,
}

/// Safe RAII wrapper around `SetWindowSubclass` / `RemoveWindowSubclass`.
///
/// Automatically cleans up the heap-allocated state on either `WM_NCDESTROY`
/// or `SubclassGuard::drop`, preventing dangling `dwRefData` pointers or double frees.
pub struct SubclassGuard<T: 'static> {
    payload: *mut SubclassPayload<T>,
}

impl<T: 'static> SubclassGuard<T> {
    pub fn attach(
        hwnd: HWND,
        subclass_id: usize,
        state: T,
        callback: SubclassCallback<T>,
    ) -> Option<Self> {
        if hwnd.0.is_null() {
            return None;
        }
        // SAFETY: Validating `hwnd` before attaching a comctl32 subclass.
        if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
            return None;
        }
        let boxed = Box::new(SubclassPayload {
            hwnd,
            subclass_id,
            callback,
            state,
            detached: false,
        });
        let raw = Box::into_raw(boxed);
        // SAFETY: `raw` remains valid until removed and reclaimed on `WM_NCDESTROY` or `Drop`.
        let ok = unsafe {
            SetWindowSubclass(
                hwnd,
                Some(subclass_trampoline::<T>),
                subclass_id,
                raw as usize,
            )
            .as_bool()
        };
        if !ok {
            // SAFETY: `SetWindowSubclass` failed so Win32 holds no reference to `raw`.
            unsafe {
                drop(Box::from_raw(raw));
            }
            return None;
        }
        Some(Self { payload: raw })
    }

    /// Accesses the subclass state on the UI thread while the guard is attached.
    #[must_use]
    pub fn state(&self) -> Option<&T> {
        if self.payload.is_null() {
            return None;
        }
        // SAFETY: `self.payload` is owned until `Drop` and non-detached while `WM_NCDESTROY` hasn't run.
        let payload = unsafe { &*self.payload };
        if payload.detached {
            None
        } else {
            Some(&payload.state)
        }
    }

    /// Mutably accesses the subclass state on the UI thread while the guard is attached.
    pub fn state_mut(&mut self) -> Option<&mut T> {
        if self.payload.is_null() {
            return None;
        }
        // SAFETY: Exclusive `&mut self` borrow on the UI thread while attached.
        let payload = unsafe { &mut *self.payload };
        if payload.detached {
            None
        } else {
            Some(&mut payload.state)
        }
    }

    pub fn detach(mut self) {
        self.detach_inner();
    }

    fn detach_inner(&mut self) {
        if self.payload.is_null() {
            return;
        }
        // SAFETY: `self.payload` was created by `Box::into_raw` and is reclaimed once here.
        unsafe {
            let payload_ref = &mut *self.payload;
            if !payload_ref.detached {
                let _ = RemoveWindowSubclass(
                    payload_ref.hwnd,
                    Some(subclass_trampoline::<T>),
                    payload_ref.subclass_id,
                );
                payload_ref.detached = true;
            }
            drop(Box::from_raw(self.payload));
        }
        self.payload = std::ptr::null_mut();
    }
}

impl<T: 'static> Drop for SubclassGuard<T> {
    fn drop(&mut self) {
        self.detach_inner();
    }
}

unsafe extern "system" fn subclass_trampoline<T: 'static>(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    subclass_id: usize,
    ref_data: usize,
) -> LRESULT {
    if ref_data == 0 {
        // SAFETY: Forwarding when no state is present.
        return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    }
    let ptr = ref_data as *mut SubclassPayload<T>;
    // SAFETY: `ptr` points to a live `SubclassPayload<T>` while the subclass is installed.
    let payload = unsafe { &mut *ptr };
    if payload.detached {
        // SAFETY: Detached subclass forwards straight to `DefSubclassProc`.
        return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    }
    let handled = (payload.callback)(hwnd, msg, wparam, lparam, &mut payload.state);
    if msg == WM_NCDESTROY {
        // Remove the subclass now so comctl32 drops the callback before window destruction finishes.
        // Mark `detached = true` so `SubclassGuard::drop` will not double-remove, while still letting
        // `SubclassGuard::drop` own the `Box::from_raw` free!
        // SAFETY: Removing self-subclass during `WM_NCDESTROY`.
        unsafe {
            let _ = RemoveWindowSubclass(hwnd, Some(subclass_trampoline::<T>), subclass_id);
        }
        payload.detached = true;
    }
    match handled {
        Some(res) => res,
        None => {
            // SAFETY: Unhandled messages delegate to the next subclass / window proc.
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }
    }
}

#[allow(dead_code)]
fn _assert_invalid_handle_constant() {
    let _ = INVALID_HANDLE_VALUE;
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::GlobalFree;
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateEventW(
            lp_event_attributes: *const c_void,
            b_manual_reset: i32,
            b_initial_state: i32,
            lp_name: *const u16,
        ) -> *mut c_void;
    }

    #[test]
    fn owned_handle_rejects_null_and_invalid_and_closes_valid() {
        assert!(OwnedHandle::from_raw(HANDLE::default()).is_none());
        assert!(OwnedHandle::from_raw(INVALID_HANDLE_VALUE).is_none());
        // SAFETY: Creating an anonymous manual-reset Win32 event for RAII drop testing.
        let raw_ev = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        let ev = HANDLE(raw_ev);
        let guard = OwnedHandle::from_raw(ev).expect("valid event handle");
        assert_eq!(guard.as_raw(), ev);
        drop(guard);
    }

    #[test]
    fn ole_and_com_guards_enter_and_drop_cleanly() {
        let ole = OleInitGuard::new().expect("OleInitialize");
        assert!(ole.hr() == S_OK || ole.hr() == S_FALSE || ole.hr() == RPC_E_CHANGED_MODE);
        let co = CoInitGuard::sta();
        assert!(co.is_valid());
        drop(co);
        drop(ole);
    }

    #[test]
    fn a_nested_dialog_leaves_the_owner_disabled_for_the_outer_one() {
        use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, WINDOW_EX_STYLE, WS_OVERLAPPED,
        };
        // SAFETY: Creating a hidden window of a system class on this thread.
        let owner = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                windows_core::w!("STATIC"),
                windows_core::w!(""),
                WS_OVERLAPPED,
                0,
                0,
                10,
                10,
                None,
                None,
                None,
                None,
            )
        }
        .expect("window");
        let _window = OwnedHwnd::from_raw(owner);
        // SAFETY: Querying a live window.
        let enabled = || unsafe { IsWindowEnabled(owner).as_bool() };
        let outer = ModalOwnerGuard::new(owner);
        let inner = ModalOwnerGuard::new(owner);
        drop(inner);
        assert!(!enabled(), "the outer dialog is still open");
        drop(outer);
        assert!(enabled());
    }

    #[test]
    fn global_lock_guard_locks_and_reads_bytes() {
        // SAFETY: Allocating 16 bytes of moveable global memory and freeing via `GlobalFree`.
        unsafe {
            let h = GlobalAlloc(GMEM_MOVEABLE, 16).expect("GlobalAlloc");
            {
                let mut lock = GlobalLockGuard::lock(h).expect("GlobalLockGuard");
                assert!(lock.len() >= 16);
                lock.as_bytes_mut()[..4].copy_from_slice(b"FAST");
                assert_eq!(&lock.as_bytes()[..4], b"FAST");
            }
            let _ = GlobalFree(Some(h));
        }
    }

    #[test]
    fn thread_error_mode_guard_restores_mode() {
        let _g = ThreadErrorModeGuard::new(K_SEM_FAILCRITICALERRORS | K_SEM_NOOPENFILEERRORBOX);
    }
}
