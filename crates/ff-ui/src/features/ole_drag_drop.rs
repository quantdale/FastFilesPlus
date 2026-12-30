//! OLE drag-and-drop (`IDataObject`, `IDropSource`, `IDropTarget`) with
//! `CF_HDROP`, `CFSTR_PREFERREDDROPEFFECT`, `CFSTR_PERFORMEDDROPEFFECT`,
//! `CFSTR_LOGICALPERFORMEDDROPEFFECT`, and async move handling (`OleDragDrop.*`).

use std::ffi::c_void;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::features::file_operations::path_for_other_programs;
use ff_protocol::windows_path::windows_path_equal;
use ff_ui_win32::extended_path::strip_extended_length_prefix;
use ff_ui_win32::guards::GlobalLockGuard;
use ff_ui_win32::util::{from_wide, to_wide_null};
use windows::Win32::Foundation::{
    DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, DV_E_FORMATETC, E_FAIL,
    E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, GlobalFree,
    OLE_E_ADVISENOTSUPPORTED, POINT, POINTL, S_OK,
};
use windows::Win32::System::Com::{
    CoTaskMemFree, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IDataObject, IDataObject_Impl,
    IEnumFORMATETC, IEnumSTATDATA, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{GHND, GMEM_MOVEABLE, GlobalAlloc};
use windows::Win32::System::Ole::{
    DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, DROPEFFECT_NONE, DoDragDrop,
    IDropSource, IDropTarget, ReleaseStgMedium,
};
use windows::Win32::UI::Shell::{
    DROPFILES, DragQueryFileW, HDROP, IShellItemArray, SHCreateShellItemArrayFromDataObject,
    SHCreateStdEnumFmtEtc, SIGDN_FILESYSPATH,
};
use windows_core::{
    BOOL, GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, PCWSTR, Ref, Result, implement,
};

const K_CF_HDROP: u16 = 15;
const K_MK_LBUTTON: u32 = 0x0001;
const K_MK_SHIFT: u32 = 0x0004;
const K_MK_CONTROL: u32 = 0x0008;
const K_DATA_E_FORMATETC: HRESULT = HRESULT(0x8004_0064u32 as i32);

pub type DropDestinationProvider = Box<dyn Fn(POINTL) -> String + Send + Sync>;
pub type FileDropHandler = Box<dyn Fn(Vec<String>, u32, String) + Send + Sync>;
pub type DropFeedbackSink = Box<dyn Fn(bool, POINTL, u32) + Send + Sync>;

/// Facade struct exported as `OleDragDrop`.
#[derive(Debug, Clone, Copy, Default)]
pub struct OleDragDrop;

impl OleDragDrop {
    pub fn create_file_data_object(
        paths: Vec<String>,
        preferred_effect: u32,
    ) -> Result<IDataObject> {
        create_file_data_object(paths, preferred_effect)
    }

    pub fn begin_file_drag(paths: Vec<String>, key_state: u32) -> u32 {
        begin_file_drag(paths, key_state)
    }

    pub fn performed_drop_effect_from_data_object(object: &IDataObject) -> Option<u32> {
        performed_drop_effect_from_data_object(object)
    }

    pub fn set_performed_drop_effect(
        object: &IDataObject,
        performed_effect: u32,
        logical_effect: u32,
    ) -> bool {
        set_performed_drop_effect(object, performed_effect, logical_effect)
    }

    #[must_use]
    pub fn source_paths_to_delete_after_drag<F>(
        effect: u32,
        source_paths: &[String],
        exists: F,
    ) -> Vec<String>
    where
        F: FnMut(&str) -> bool,
    {
        source_paths_to_delete_after_drag(effect, source_paths, exists)
    }

    #[must_use]
    pub fn determine_drop_effect(
        key_state: u32,
        allowed_effects: u32,
        source_paths: &[String],
        destination: &str,
    ) -> u32 {
        determine_drop_effect(key_state, allowed_effects, source_paths, destination)
    }

    #[must_use]
    pub fn create_file_drop_target(
        destination: DropDestinationProvider,
        handler: FileDropHandler,
        feedback: Option<DropFeedbackSink>,
    ) -> IDropTarget {
        create_file_drop_target(destination, handler, feedback)
    }
}

/// Computes the pane index (`0` or `1`) for a dual-pane horizontal drop X DIP coordinate.
#[must_use]
pub fn pane_index_for_drop_point(client_x_dip: f32, viewport_width_dip: f32) -> usize {
    if viewport_width_dip <= 0.0 {
        return 0;
    }
    if client_x_dip < viewport_width_dip / 2.0 {
        0
    } else {
        1
    }
}

/// Converts a screen `POINTL` drop point to viewport-DIP client X using `ClientToScreen` origin.
#[must_use]
pub fn drop_point_client_x_dip(
    point: POINTL,
    client_origin: POINT,
    mut scale: f32,
    content_left_dip: f32,
) -> f32 {
    if scale <= 0.0 {
        scale = 1.0;
    }
    (point.x as f32 - client_origin.x as f32) / scale - content_left_dip
}

fn drop_format() -> FORMATETC {
    FORMATETC {
        cfFormat: K_CF_HDROP,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    }
}

fn register_format(name: &str) -> u16 {
    let w = to_wide_null(name);
    // SAFETY: `w` is NUL-terminated UTF-16.
    unsafe { RegisterClipboardFormatW(PCWSTR(w.as_ptr())) as u16 }
}

fn preferred_drop_effect_format() -> u16 {
    register_format("Preferred DropEffect")
}

fn performed_drop_effect_format() -> u16 {
    register_format("Performed DropEffect")
}

fn logical_performed_drop_effect_format() -> u16 {
    register_format("Logical Performed DropEffect")
}

fn store_dword_medium(value: u32) -> Result<STGMEDIUM> {
    // SAFETY: Allocating 4 bytes of moveable global memory for a `DWORD` drop effect.
    unsafe {
        let storage = GlobalAlloc(GMEM_MOVEABLE, std::mem::size_of::<u32>())?;
        {
            let Some(mut lock) = GlobalLockGuard::lock(storage) else {
                let _ = GlobalFree(Some(storage));
                return Err(windows_core::Error::from_hresult(E_OUTOFMEMORY));
            };
            *lock.as_mut_ptr().cast::<u32>() = value;
        }
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: storage },
            pUnkForRelease: std::mem::ManuallyDrop::new(None),
        })
    }
}

fn extract_paths(object: Option<&IDataObject>) -> Vec<String> {
    let Some(obj) = object else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    let fmt = drop_format();
    // SAFETY: Querying `CF_HDROP` via `IDataObject::GetData` and locking `HGLOBAL` safely.
    if let Ok(mut medium) = unsafe { obj.GetData(&fmt) } {
        // SAFETY: Reading `DROPFILES` / `HDROP` from `STGMEDIUM` and releasing it via `ReleaseStgMedium`.
        unsafe {
            if medium.tymed == TYMED_HGLOBAL.0 as u32
                && let Some(lock) = GlobalLockGuard::lock(medium.u.hGlobal)
            {
                let hdrop = HDROP(lock.as_ptr().cast_mut());
                let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, None);
                for idx in 0..count {
                    let len = DragQueryFileW(hdrop, idx, None);
                    if len == 0 {
                        continue;
                    }
                    let mut buf = vec![0u16; (len as usize) + 1];
                    let written = DragQueryFileW(hdrop, idx, Some(&mut buf));
                    if written > 0 {
                        paths.push(strip_extended_length_prefix(&from_wide(
                            &buf[..written as usize],
                        )));
                    }
                }
            }
            ReleaseStgMedium(&raw mut medium);
        }
        return paths;
    }

    // SAFETY: Fallback to `SHCreateShellItemArrayFromDataObject` for virtual shell items.
    if let Ok(items) = unsafe { SHCreateShellItemArrayFromDataObject::<_, IShellItemArray>(obj) } {
        // SAFETY: `items` is a valid COM `IShellItemArray`.
        let count = unsafe { items.GetCount().unwrap_or(0) };
        for idx in 0..count {
            // SAFETY: Accessing valid item index `< count`.
            if let Ok(item) = unsafe { items.GetItemAt(idx) } {
                // SAFETY: Reading file-system display name allocated by Shell COM.
                if let Ok(pwstr) = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }
                    && !pwstr.is_null()
                {
                    // SAFETY: `pwstr` is NUL-terminated UTF-16 allocated by Shell COM; freed via `CoTaskMemFree`.
                    unsafe {
                        paths.push(pwstr.to_string().unwrap_or_default());
                        CoTaskMemFree(Some(pwstr.0.cast::<c_void>()));
                    }
                }
            }
        }
    }
    paths
}

#[derive(Default)]
struct FileDataObjectState {
    performed_effect: u32,
    performed_written: bool,
    logical_effect: u32,
    logical_written: bool,
}

#[implement(IDataObject)]
struct FileDataObject {
    paths: Vec<String>,
    preferred_effect: u32,
    state: Mutex<FileDataObjectState>,
}

impl FileDataObject {
    fn new(paths: Vec<String>, preferred_effect: u32) -> Self {
        Self {
            paths: paths.iter().map(|p| path_for_other_programs(p)).collect(),
            preferred_effect,
            state: Mutex::new(FileDataObjectState::default()),
        }
    }
}

impl IDataObject_Impl for FileDataObject_Impl {
    fn GetData(&self, pformatetcin: *const FORMATETC) -> Result<STGMEDIUM> {
        if pformatetcin.is_null() {
            return Err(windows_core::Error::from_hresult(E_POINTER));
        }
        let hr = self.QueryGetData(pformatetcin);
        if hr.is_err() {
            return Err(windows_core::Error::from_hresult(hr));
        }
        // SAFETY: `pformatetcin` was validated non-null and `QueryGetData` succeeded.
        let fmt = unsafe { &*pformatetcin };
        let cf = fmt.cfFormat;

        if cf != 0 && cf == preferred_drop_effect_format() {
            return store_dword_medium(self.preferred_effect);
        }
        if cf != 0 && cf == performed_drop_effect_format() {
            let val = self.state.lock().map_or(0, |s| s.performed_effect);
            return store_dword_medium(val);
        }
        if cf != 0 && cf == logical_performed_drop_effect_format() {
            let val = self.state.lock().map_or(0, |s| s.logical_effect);
            return store_dword_medium(val);
        }

        let mut wide_paths: Vec<Vec<u16>> = Vec::with_capacity(self.paths.len());
        let mut total_units = 1usize;
        for p in &self.paths {
            let w = to_wide_null(p);
            total_units = total_units
                .checked_add(w.len())
                .ok_or_else(|| windows_core::Error::from_hresult(E_OUTOFMEMORY))?;
            wide_paths.push(w);
        }
        let header_bytes = std::mem::size_of::<DROPFILES>();
        let payload_bytes = total_units
            .checked_mul(std::mem::size_of::<u16>())
            .ok_or_else(|| windows_core::Error::from_hresult(E_OUTOFMEMORY))?;
        let total_bytes = header_bytes
            .checked_add(payload_bytes)
            .ok_or_else(|| windows_core::Error::from_hresult(E_OUTOFMEMORY))?;

        // SAFETY: Allocating `DROPFILES` + double-NUL UTF-16 path list in `HGLOBAL`.
        unsafe {
            let storage = GlobalAlloc(GHND, total_bytes)?;
            {
                let Some(mut lock) = GlobalLockGuard::lock(storage) else {
                    let _ = GlobalFree(Some(storage));
                    return Err(windows_core::Error::from_hresult(E_OUTOFMEMORY));
                };
                let hdr = lock.as_mut_ptr().cast::<DROPFILES>();
                (*hdr).pFiles = header_bytes as u32;
                (*hdr).fWide = true.into();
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
            Ok(STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 { hGlobal: storage },
                pUnkForRelease: std::mem::ManuallyDrop::new(None),
            })
        }
    }

    fn GetDataHere(&self, _pformatetc: *const FORMATETC, _pmedium: *mut STGMEDIUM) -> Result<()> {
        Err(windows_core::Error::from_hresult(K_DATA_E_FORMATETC))
    }

    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        if pformatetc.is_null() {
            return E_POINTER;
        }
        // SAFETY: `pformatetc` is non-null.
        let fmt = unsafe { &*pformatetc };
        if fmt.dwAspect != DVASPECT_CONTENT.0 || (fmt.tymed & (TYMED_HGLOBAL.0 as u32)) == 0 {
            return DV_E_FORMATETC;
        }
        if fmt.cfFormat == K_CF_HDROP {
            return S_OK;
        }
        if fmt.cfFormat != 0
            && fmt.cfFormat == preferred_drop_effect_format()
            && self.preferred_effect != DROPEFFECT_NONE.0
        {
            return S_OK;
        }
        if let Ok(st) = self.state.lock() {
            if fmt.cfFormat != 0
                && fmt.cfFormat == performed_drop_effect_format()
                && st.performed_written
            {
                return S_OK;
            }
            if fmt.cfFormat != 0
                && fmt.cfFormat == logical_performed_drop_effect_format()
                && st.logical_written
            {
                return S_OK;
            }
        }
        DV_E_FORMATETC
    }

    fn GetCanonicalFormatEtc(
        &self,
        _pformatectin: *const FORMATETC,
        pformatetcout: *mut FORMATETC,
    ) -> HRESULT {
        if !pformatetcout.is_null() {
            // SAFETY: Clearing `ptd` on caller-supplied output `FORMATETC`.
            unsafe {
                (*pformatetcout).ptd = std::ptr::null_mut();
            }
        }
        E_NOTIMPL
    }

    fn SetData(
        &self,
        pformatetc: *const FORMATETC,
        pmedium: *const STGMEDIUM,
        frelease: BOOL,
    ) -> Result<()> {
        if pformatetc.is_null() || pmedium.is_null() {
            return Err(windows_core::Error::from_hresult(E_POINTER));
        }
        // SAFETY: Both pointers are validated non-null.
        let fmt = unsafe { &*pformatetc };
        // SAFETY: `pmedium` is validated non-null; copied into mutable local if `frelease` is true.
        let mut med = unsafe { std::ptr::read(pmedium) };

        let perf = performed_drop_effect_format();
        let logical = logical_performed_drop_effect_format();
        let is_perf = perf != 0 && fmt.cfFormat == perf;
        let is_logical = logical != 0 && fmt.cfFormat == logical;
        if (!is_perf && !is_logical)
            || fmt.dwAspect != DVASPECT_CONTENT.0
            || (fmt.tymed & (TYMED_HGLOBAL.0 as u32)) == 0
            || med.tymed != TYMED_HGLOBAL.0 as u32
        {
            return Err(windows_core::Error::from_hresult(E_NOTIMPL));
        }
        // SAFETY: `med.tymed == TYMED_HGLOBAL` verified above.
        let hglobal = unsafe { med.u.hGlobal };
        let Some(lock) = GlobalLockGuard::lock(hglobal) else {
            return Err(windows_core::Error::from_hresult(E_FAIL));
        };
        if lock.len() < std::mem::size_of::<u32>() {
            return Err(windows_core::Error::from_hresult(E_FAIL));
        }
        // SAFETY: `lock.len() >= 4` bytes.
        let val = unsafe { *lock.as_ptr().cast::<u32>() };
        drop(lock);

        if let Ok(mut st) = self.state.lock() {
            if is_perf {
                st.performed_effect = val;
                st.performed_written = true;
            } else {
                st.logical_effect = val;
                st.logical_written = true;
            }
        }
        if frelease.as_bool() {
            // SAFETY: Caller transferred ownership of `pmedium` via `frelease = TRUE`.
            unsafe {
                ReleaseStgMedium(&raw mut med);
            }
        }
        Ok(())
    }

    fn EnumFormatEtc(&self, dwdirection: u32) -> Result<IEnumFORMATETC> {
        if dwdirection != 1 {
            // DATADIR_GET = 1
            return Err(windows_core::Error::from_hresult(E_NOTIMPL));
        }
        let mut formats = Vec::with_capacity(3);
        formats.push(drop_format());
        let pref = preferred_drop_effect_format();
        if pref != 0 && self.preferred_effect != DROPEFFECT_NONE.0 {
            formats.push(FORMATETC {
                cfFormat: pref,
                ptd: std::ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            });
        }
        let perf = performed_drop_effect_format();
        if perf != 0 && self.state.lock().is_ok_and(|s| s.performed_written) {
            formats.push(FORMATETC {
                cfFormat: perf,
                ptd: std::ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            });
        }
        // SAFETY: `formats` slice is valid for `SHCreateStdEnumFmtEtc`.
        unsafe { SHCreateStdEnumFmtEtc(&formats) }
    }

    fn DAdvise(
        &self,
        _pformatetc: *const FORMATETC,
        _advf: u32,
        _padvsink: Ref<'_, IAdviseSink>,
    ) -> Result<u32> {
        Err(windows_core::Error::from_hresult(OLE_E_ADVISENOTSUPPORTED))
    }

    fn DUnadvise(&self, _dwconnection: u32) -> Result<()> {
        Err(windows_core::Error::from_hresult(OLE_E_ADVISENOTSUPPORTED))
    }

    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(windows_core::Error::from_hresult(OLE_E_ADVISENOTSUPPORTED))
    }
}

#[repr(C)]
struct DropSourceVtbl {
    base__: IUnknown_Vtbl,
    query_continue_drag: unsafe extern "system" fn(*mut c_void, BOOL, u32) -> HRESULT,
    give_feedback: unsafe extern "system" fn(*mut c_void, DROPEFFECT) -> HRESULT,
}

#[repr(C)]
struct FileDropSourceCom {
    vtbl: *const DropSourceVtbl,
    ref_count: AtomicU32,
}

static FILE_DROP_SOURCE_VTBL: DropSourceVtbl = DropSourceVtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: drop_source_query_interface,
        AddRef: drop_source_add_ref,
        Release: drop_source_release,
    },
    query_continue_drag: drop_source_query_continue,
    give_feedback: drop_source_give_feedback,
};

unsafe extern "system" fn drop_source_query_interface(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return E_POINTER;
    }
    // SAFETY: Caller passed valid `ppv`; zero-initialize before checking `riid`.
    unsafe {
        *ppv = std::ptr::null_mut();
    }
    if riid.is_null() {
        return E_POINTER;
    }
    // SAFETY: `riid` is non-null.
    let iid = unsafe { *riid };
    if iid == IUnknown::IID || iid == IDropSource::IID {
        // SAFETY: Incrementing reference count and returning self COM pointer.
        unsafe {
            *ppv = this;
            drop_source_add_ref(this);
        }
        S_OK
    } else {
        E_NOINTERFACE
    }
}

unsafe extern "system" fn drop_source_add_ref(this: *mut c_void) -> u32 {
    // SAFETY: `this` points to a heap-allocated `FileDropSourceCom`.
    let obj = unsafe { &*this.cast::<FileDropSourceCom>() };
    obj.ref_count.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn drop_source_release(this: *mut c_void) -> u32 {
    // SAFETY: `this` points to a heap-allocated `FileDropSourceCom`.
    let prev = unsafe {
        (*this.cast::<FileDropSourceCom>())
            .ref_count
            .fetch_sub(1, Ordering::Release)
    };
    let next = prev.saturating_sub(1);
    if next == 0 {
        std::sync::atomic::fence(Ordering::Acquire);
        // SAFETY: Last reference dropped; freeing `Box<FileDropSourceCom>`.
        unsafe {
            drop(Box::from_raw(this.cast::<FileDropSourceCom>()));
        }
    }
    next
}

unsafe extern "system" fn drop_source_query_continue(
    _this: *mut c_void,
    fescapepressed: BOOL,
    grfkeystate: u32,
) -> HRESULT {
    if fescapepressed.as_bool() {
        return DRAGDROP_S_CANCEL;
    }
    if (grfkeystate & K_MK_LBUTTON) == 0 {
        return DRAGDROP_S_DROP;
    }
    S_OK
}

unsafe extern "system" fn drop_source_give_feedback(
    _this: *mut c_void,
    _dweffect: DROPEFFECT,
) -> HRESULT {
    DRAGDROP_S_USEDEFAULTCURSORS
}

fn create_file_drop_source() -> IDropSource {
    let boxed = Box::new(FileDropSourceCom {
        vtbl: &FILE_DROP_SOURCE_VTBL,
        ref_count: AtomicU32::new(1),
    });
    // SAFETY: `FileDropSourceCom` layout matches `IDropSource` COM ABI with initial refcount 1.
    unsafe { IDropSource::from_raw(Box::into_raw(boxed).cast()) }
}

#[repr(C)]
struct DropTargetVtbl {
    base__: IUnknown_Vtbl,
    drag_enter: unsafe extern "system" fn(
        *mut c_void,
        *mut c_void,
        u32,
        POINTL,
        *mut DROPEFFECT,
    ) -> HRESULT,
    drag_over: unsafe extern "system" fn(*mut c_void, u32, POINTL, *mut DROPEFFECT) -> HRESULT,
    drag_leave: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    drop_fn: unsafe extern "system" fn(
        *mut c_void,
        *mut c_void,
        u32,
        POINTL,
        *mut DROPEFFECT,
    ) -> HRESULT,
}

#[repr(C)]
struct FileDropTargetCom {
    vtbl: *const DropTargetVtbl,
    ref_count: AtomicU32,
    destination: DropDestinationProvider,
    handler: FileDropHandler,
    feedback: Option<DropFeedbackSink>,
    paths: Mutex<Vec<String>>,
}

static FILE_DROP_TARGET_VTBL: DropTargetVtbl = DropTargetVtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: drop_target_query_interface,
        AddRef: drop_target_add_ref,
        Release: drop_target_release,
    },
    drag_enter: drop_target_drag_enter,
    drag_over: drop_target_drag_over,
    drag_leave: drop_target_drag_leave,
    drop_fn: drop_target_drop,
};

impl FileDropTargetCom {
    fn notify_feedback(&self, active: bool, point: POINTL, effect: u32) {
        if let Some(cb) = self.feedback.as_ref() {
            cb(active, point, effect);
        }
    }
}

unsafe extern "system" fn drop_target_query_interface(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return E_POINTER;
    }
    // SAFETY: Caller passed valid `ppv`.
    unsafe {
        *ppv = std::ptr::null_mut();
    }
    if riid.is_null() {
        return E_POINTER;
    }
    // SAFETY: `riid` is non-null.
    let iid = unsafe { *riid };
    if iid == IUnknown::IID || iid == IDropTarget::IID {
        // SAFETY: Incrementing refcount and returning `this`.
        unsafe {
            *ppv = this;
            drop_target_add_ref(this);
        }
        S_OK
    } else {
        E_NOINTERFACE
    }
}

unsafe extern "system" fn drop_target_add_ref(this: *mut c_void) -> u32 {
    // SAFETY: `this` points to a heap-allocated `FileDropTargetCom`.
    let obj = unsafe { &*this.cast::<FileDropTargetCom>() };
    obj.ref_count.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn drop_target_release(this: *mut c_void) -> u32 {
    // SAFETY: `this` points to a heap-allocated `FileDropTargetCom`.
    let prev = unsafe {
        (*this.cast::<FileDropTargetCom>())
            .ref_count
            .fetch_sub(1, Ordering::Release)
    };
    let next = prev.saturating_sub(1);
    if next == 0 {
        std::sync::atomic::fence(Ordering::Acquire);
        // SAFETY: Last COM reference released; freeing `Box<FileDropTargetCom>`.
        unsafe {
            drop(Box::from_raw(this.cast::<FileDropTargetCom>()));
        }
    }
    next
}

unsafe extern "system" fn drop_target_drag_enter(
    this: *mut c_void,
    pdataobj: *mut c_void,
    grfkeystate: u32,
    pt: POINTL,
    pdweffect: *mut DROPEFFECT,
) -> HRESULT {
    if pdweffect.is_null() {
        return E_POINTER;
    }
    // SAFETY: `this` is valid `FileDropTargetCom`; `pdataobj` is a borrowed `IDataObject` pointer.
    let target = unsafe { &*this.cast::<FileDropTargetCom>() };
    // SAFETY: Borrowing non-owning `IDataObject` interface for path extraction.
    let obj_ref = unsafe { IDataObject::from_raw_borrowed(&pdataobj) };
    let extracted = extract_paths(obj_ref);
    let dest = (target.destination)(pt);
    // SAFETY: `pdweffect` was validated non-null.
    let allowed = unsafe { (*pdweffect).0 };
    let chosen = determine_drop_effect(grfkeystate, allowed, &extracted, &dest);
    if let Ok(mut p) = target.paths.lock() {
        *p = extracted;
    }
    // SAFETY: Writing negotiated `DROPEFFECT` back to caller pointer.
    unsafe {
        *pdweffect = DROPEFFECT(chosen);
    }
    target.notify_feedback(true, pt, chosen);
    S_OK
}

unsafe extern "system" fn drop_target_drag_over(
    this: *mut c_void,
    grfkeystate: u32,
    pt: POINTL,
    pdweffect: *mut DROPEFFECT,
) -> HRESULT {
    if pdweffect.is_null() {
        return E_POINTER;
    }
    // SAFETY: `this` is valid `FileDropTargetCom`.
    let target = unsafe { &*this.cast::<FileDropTargetCom>() };
    let dest = (target.destination)(pt);
    // SAFETY: `pdweffect` is non-null.
    let allowed = unsafe { (*pdweffect).0 };
    let chosen = {
        let paths = target
            .paths
            .lock()
            .map_or_else(|_| Vec::new(), |g| g.clone());
        determine_drop_effect(grfkeystate, allowed, &paths, &dest)
    };
    // SAFETY: Updating `pdweffect`.
    unsafe {
        *pdweffect = DROPEFFECT(chosen);
    }
    target.notify_feedback(true, pt, chosen);
    S_OK
}

unsafe extern "system" fn drop_target_drag_leave(this: *mut c_void) -> HRESULT {
    // SAFETY: `this` is valid `FileDropTargetCom`.
    let target = unsafe { &*this.cast::<FileDropTargetCom>() };
    if let Ok(mut p) = target.paths.lock() {
        p.clear();
    }
    target.notify_feedback(false, POINTL::default(), DROPEFFECT_NONE.0);
    S_OK
}

unsafe extern "system" fn drop_target_drop(
    this: *mut c_void,
    pdataobj: *mut c_void,
    grfkeystate: u32,
    pt: POINTL,
    pdweffect: *mut DROPEFFECT,
) -> HRESULT {
    if pdweffect.is_null() {
        return E_POINTER;
    }
    // SAFETY: `this` is valid `FileDropTargetCom`.
    let target = unsafe { &*this.cast::<FileDropTargetCom>() };
    // SAFETY: Borrowing non-owning `IDataObject` interface.
    let obj_ref = unsafe { IDataObject::from_raw_borrowed(&pdataobj) };
    let paths = extract_paths(obj_ref);
    let destination = (target.destination)(pt);
    // SAFETY: `pdweffect` is non-null.
    let allowed = unsafe { (*pdweffect).0 };
    let chosen = determine_drop_effect(grfkeystate, allowed, &paths, &destination);
    target.notify_feedback(false, pt, chosen);

    let mut reported_effect = chosen;
    if chosen != DROPEFFECT_NONE.0 && !paths.is_empty() {
        (target.handler)(paths, chosen, destination);
        if let Some(obj) = obj_ref {
            if chosen == DROPEFFECT_MOVE.0 {
                // Async move: publish DROPEFFECT_NONE performed + DROPEFFECT_MOVE logical
                // so external drag sources (e.g. Explorer) do not delete in-flight files.
                set_performed_drop_effect(obj, DROPEFFECT_NONE.0, DROPEFFECT_MOVE.0);
                reported_effect = DROPEFFECT_NONE.0;
            } else {
                set_performed_drop_effect(obj, chosen, DROPEFFECT_NONE.0);
            }
        } else if chosen == DROPEFFECT_MOVE.0 {
            reported_effect = DROPEFFECT_NONE.0;
        }
    }
    // SAFETY: Returning effective drop result to OLE caller.
    unsafe {
        *pdweffect = DROPEFFECT(reported_effect);
    }
    if let Ok(mut p) = target.paths.lock() {
        p.clear();
    }
    S_OK
}

/// Creates a COM `IDataObject` serving `CF_HDROP` and optional `CFSTR_PREFERREDDROPEFFECT`.
pub fn create_file_data_object(paths: Vec<String>, preferred_effect: u32) -> Result<IDataObject> {
    if paths.is_empty() {
        return Err(windows_core::Error::from_hresult(E_INVALIDARG));
    }
    Ok(FileDataObject::new(paths, preferred_effect).into())
}

/// Starts a synchronous OLE drag-and-drop session with modifier-derived preferred effect
/// and returns the effective performed drop effect.
pub fn begin_file_drag(paths: Vec<String>, key_state: u32) -> u32 {
    let preferred = if (key_state & K_MK_CONTROL) != 0 && (key_state & K_MK_SHIFT) != 0 {
        DROPEFFECT_LINK.0
    } else if (key_state & K_MK_CONTROL) != 0 {
        DROPEFFECT_COPY.0
    } else if (key_state & K_MK_SHIFT) != 0 {
        DROPEFFECT_MOVE.0
    } else {
        DROPEFFECT_NONE.0
    };
    let Ok(object) = create_file_data_object(paths, preferred) else {
        return DROPEFFECT_NONE.0;
    };
    let source = create_file_drop_source();
    let mut effect = DROPEFFECT_NONE;
    // SAFETY: Running `DoDragDrop` on the OLE STA thread with valid COM objects.
    let hr = unsafe {
        DoDragDrop(
            &object,
            &source,
            DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK,
            &raw mut effect,
        )
    };
    if hr != DRAGDROP_S_DROP {
        return DROPEFFECT_NONE.0;
    }
    if let Some(performed) = performed_drop_effect_from_data_object(&object) {
        return performed;
    }
    effect.0
}

/// Reads `CFSTR_PERFORMEDDROPEFFECT` or `CFSTR_LOGICALPERFORMEDDROPEFFECT` from `object`.
pub fn performed_drop_effect_from_data_object(object: &IDataObject) -> Option<u32> {
    let read_dword = |cf: u16| -> Option<u32> {
        if cf == 0 {
            return None;
        }
        let query = FORMATETC {
            cfFormat: cf,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        // SAFETY: Reading `HGLOBAL` `DWORD` via `IDataObject::GetData`.
        let mut medium = unsafe { object.GetData(&query).ok()? };
        let mut res = None;
        if medium.tymed == TYMED_HGLOBAL.0 as u32 {
            // SAFETY: `medium.tymed == TYMED_HGLOBAL`.
            let hg = unsafe { medium.u.hGlobal };
            if let Some(lock) = GlobalLockGuard::lock(hg)
                && lock.len() >= std::mem::size_of::<u32>()
            {
                // SAFETY: `lock.len() >= 4`.
                res = Some(unsafe { *lock.as_ptr().cast::<u32>() });
            }
        }
        // SAFETY: Releasing caller-owned `STGMEDIUM`.
        unsafe {
            ReleaseStgMedium(&raw mut medium);
        }
        res
    };

    read_dword(performed_drop_effect_format())
        .or_else(|| read_dword(logical_performed_drop_effect_format()))
}

/// Writes `CFSTR_PERFORMEDDROPEFFECT` (and optionally `CFSTR_LOGICALPERFORMEDDROPEFFECT`)
/// onto `object`.
pub fn set_performed_drop_effect(
    object: &IDataObject,
    performed_effect: u32,
    logical_effect: u32,
) -> bool {
    let write_fmt = |cf: u16, val: u32| -> bool {
        if cf == 0 {
            return false;
        }
        let fmt = FORMATETC {
            cfFormat: cf,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        let Ok(mut med) = store_dword_medium(val) else {
            return false;
        };
        // SAFETY: Calling `SetData` with `fRelease = TRUE`; releasing medium manually if `SetData` fails.
        let ok = unsafe { object.SetData(&fmt, &med, true).is_ok() };
        if !ok {
            // SAFETY: `SetData` failed so ownership remained with us.
            unsafe {
                ReleaseStgMedium(&raw mut med);
            }
        }
        ok
    };

    let ok = write_fmt(performed_drop_effect_format(), performed_effect);
    if logical_effect != DROPEFFECT_NONE.0 {
        let _ = write_fmt(logical_performed_drop_effect_format(), logical_effect);
    }
    ok
}

/// Returns only the drag-out source paths that still exist when `effect == DROPEFFECT_MOVE`.
#[must_use]
pub fn source_paths_to_delete_after_drag<F>(
    effect: u32,
    source_paths: &[String],
    mut exists: F,
) -> Vec<String>
where
    F: FnMut(&str) -> bool,
{
    if effect != DROPEFFECT_MOVE.0 {
        return Vec::new();
    }
    source_paths.iter().filter(|p| exists(p)).cloned().collect()
}

fn path_root_name(path: &str) -> String {
    let trimmed = path.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' {
        return trimmed[..2].to_owned();
    }
    if let Some(rest) = trimmed.strip_prefix("\\\\") {
        let mut parts = rest.split('\\');
        if let (Some(srv), Some(share)) = (parts.next(), parts.next()) {
            return format!("\\\\{srv}\\{share}");
        }
    }
    Path::new(trimmed)
        .ancestors()
        .last()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Determines the negotiated `DROPEFFECT` from modifier keys, allowed effects,
/// and same-root vs cross-root heuristic.
#[must_use]
pub fn determine_drop_effect(
    key_state: u32,
    allowed_effects: u32,
    source_paths: &[String],
    destination: &str,
) -> u32 {
    if source_paths.is_empty() || destination.is_empty() {
        return DROPEFFECT_NONE.0;
    }
    let preferred = if (key_state & K_MK_CONTROL) != 0 && (key_state & K_MK_SHIFT) != 0 {
        DROPEFFECT_LINK.0
    } else if (key_state & K_MK_CONTROL) != 0 {
        DROPEFFECT_COPY.0
    } else if (key_state & K_MK_SHIFT) != 0 {
        DROPEFFECT_MOVE.0
    } else {
        let src_root = path_root_name(&source_paths[0]);
        let dst_root = path_root_name(destination);
        if windows_path_equal(&src_root, &dst_root) {
            DROPEFFECT_MOVE.0
        } else {
            DROPEFFECT_COPY.0
        }
    };
    if (allowed_effects & preferred) != 0 {
        preferred
    } else {
        DROPEFFECT_NONE.0
    }
}

/// Creates a COM `IDropTarget` with drop-point destination resolution and presentation feedback.
#[must_use]
pub fn create_file_drop_target(
    destination: DropDestinationProvider,
    handler: FileDropHandler,
    feedback: Option<DropFeedbackSink>,
) -> IDropTarget {
    let boxed = Box::new(FileDropTargetCom {
        vtbl: &FILE_DROP_TARGET_VTBL,
        ref_count: AtomicU32::new(1),
        destination,
        handler,
        feedback,
        paths: Mutex::new(Vec::new()),
    });
    // SAFETY: `FileDropTargetCom` layout matches `IDropTarget` COM ABI with initial refcount 1.
    unsafe { IDropTarget::from_raw(Box::into_raw(boxed).cast()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drop_effect_negotiation_and_async_move_performed_effect() {
        let src_c = vec![r"C:\Alpha\file.txt".to_owned()];
        assert_eq!(
            determine_drop_effect(0, DROPEFFECT_COPY.0 | DROPEFFECT_MOVE.0, &src_c, r"C:\Beta"),
            DROPEFFECT_MOVE.0
        );
        assert_eq!(
            determine_drop_effect(0, DROPEFFECT_COPY.0 | DROPEFFECT_MOVE.0, &src_c, r"D:\Beta"),
            DROPEFFECT_COPY.0
        );
        assert_eq!(
            determine_drop_effect(
                K_MK_CONTROL,
                DROPEFFECT_COPY.0 | DROPEFFECT_MOVE.0,
                &src_c,
                r"C:\Beta"
            ),
            DROPEFFECT_COPY.0
        );

        let obj = create_file_data_object(src_c.clone(), DROPEFFECT_MOVE.0).expect("data object");
        assert!(set_performed_drop_effect(
            &obj,
            DROPEFFECT_NONE.0,
            DROPEFFECT_MOVE.0
        ));
        assert_eq!(
            performed_drop_effect_from_data_object(&obj),
            Some(DROPEFFECT_NONE.0)
        );
        assert!(source_paths_to_delete_after_drag(DROPEFFECT_NONE.0, &src_c, |_| true).is_empty());
        assert_eq!(
            source_paths_to_delete_after_drag(DROPEFFECT_MOVE.0, &src_c, |_| true),
            src_c
        );
    }
}
