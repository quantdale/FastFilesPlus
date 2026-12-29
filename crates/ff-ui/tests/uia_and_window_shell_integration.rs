//! Windows integration tests for `UiaBridge` COM providers, `OwnedMessageDrain`,
//! and `WindowShell` HWND non-client frame / UIA / teardown lifecycle.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ff_ui::features::{CommandPalette, QuickLookWindow, SettingsDialog};
use ff_ui::shell::window_shell::WindowShell;
use ff_ui::shell_bridge::{
    BridgeCommandContext, BridgeHwnd, CommandPaletteHost, SettingsDialogHost,
};
use ff_ui_core::seams::uia_identity::uia_hash_str;
use ff_ui_core::ui_theme::RectF;
use ff_ui_core::uia::{
    ScreenRect, UiaColumnInfo, UiaColumnStatus, UiaEventKind, UiaEventNotification, UiaEventRouter,
    UiaItemInfo, UiaOwnerState, UiaSearchResultInfo, UiaSurface, UiaViewGeometry,
};
use ff_ui_win32::guards::{OleInitGuard, OwnedHwnd};
use ff_ui_win32::native_chrome::hit_test::HTMAXBUTTON;
use ff_ui_win32::owned_message_drain::drain_owned_messages_on_destroy;
use ff_ui_win32::uia_bridge::{
    K_UIA_E_ELEMENTNOTAVAILABLE, UiaActionBinding, UiaAdvisedEvents, UiaMutationChannel,
    UiaNodeDescriptor, UiaNodeKey, UiaProviderModel, UiaQueuedMutation, UiaRootProvider,
    UiaSurfaceNamespace, UiaTreeSnapshot, bind_uia_event_router, disconnect_uia_provider,
    handle_wm_getobject,
};
use ff_ui_win32::util::{dpi_scale_for_window, from_wide, to_wide_null};
use parking_lot::Mutex;
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WAIT_ABANDONED, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::System::Com::SAFEARRAY;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{
    SafeArrayDestroy, SafeArrayGetElement, SafeArrayGetLBound, SafeArrayGetUBound,
};
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, GetCurrentThreadId, INFINITE, ReleaseMutex,
    WaitForSingleObject,
};
use windows::Win32::UI::Accessibility::{
    ExpandCollapseState_Collapsed, IExpandCollapseProvider, IInvokeProvider,
    IRawElementProviderAdviseEvents, IRawElementProviderFragment, IRawElementProviderFragmentRoot,
    IRawElementProviderSimple, IScrollItemProvider, ISelectionItemProvider, ISelectionProvider,
    NavigateDirection_FirstChild, NavigateDirection_LastChild, NavigateDirection_NextSibling,
    NavigateDirection_Parent, NavigateDirection_PreviousSibling, UIA_AutomationFocusChangedEventId,
    UIA_AutomationIdPropertyId, UIA_ControlTypePropertyId, UIA_ListControlTypeId,
    UIA_ListItemControlTypeId, UIA_NamePropertyId, UIA_WindowControlTypeId, UiaAppendRuntimeId,
    UiaRootObjectId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    VK_DOWN, VK_ESCAPE, VK_F4, VK_F5, VK_RETURN, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, EnumThreadWindows, FindWindowExW,
    GWLP_USERDATA, GetClassNameW, GetClientRect, GetWindowLongPtrW, IsWindow, LB_GETCOUNT,
    LB_GETCURSEL, MSG, MsgWaitForMultipleObjects, NCCALCSIZE_PARAMS, PM_NOREMOVE, PM_REMOVE,
    PeekMessageW, PostMessageW, PostQuitMessage, QS_ALLINPUT, RegisterClassW, SW_HIDE, SW_SHOW,
    SendMessageW, SetForegroundWindow, SetWindowLongPtrW, ShowWindow, TranslateMessage,
    WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_GETOBJECT, WM_KEYDOWN, WM_NCCALCSIZE, WM_NCHITTEST,
    WM_NCMOUSEMOVE, WM_PAINT, WM_QUIT, WM_SIZE, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};
use windows_core::{BOOL, Interface, PCWSTR};

const K_GR_GDIOBJECTS: u32 = 0;

static PROCESS_WINDOW_GUARD: Mutex<()> = Mutex::new(());

struct CrossProcessWindowGuard {
    named_mutex: HANDLE,
    _process_guard: parking_lot::MutexGuard<'static, ()>,
}

impl Drop for CrossProcessWindowGuard {
    fn drop(&mut self) {
        if !self.named_mutex.is_invalid() && !self.named_mutex.0.is_null() {
            // SAFETY: `self.named_mutex` was acquired by `WaitForSingleObject` on this thread.
            unsafe {
                let _ = ReleaseMutex(self.named_mutex);
                let _ = CloseHandle(self.named_mutex);
            }
        }
    }
}

fn acquire_ui_test_window_guard() -> CrossProcessWindowGuard {
    let process_guard = PROCESS_WINDOW_GUARD.lock();
    let name_w = to_wide_null(r"Local\FastFiles.UiTestWindowGuard");
    // SAFETY: Creating/opening cross-process named Win32 mutex and waiting for exclusive ownership.
    let named_mutex = unsafe {
        let h = CreateMutexW(None, false, PCWSTR(name_w.as_ptr())).expect("CreateMutexW");
        let wait_res = WaitForSingleObject(h, INFINITE);
        assert!(
            wait_res == WAIT_OBJECT_0 || wait_res == WAIT_ABANDONED,
            "WaitForSingleObject failed: {:?}",
            wait_res
        );
        h
    };
    CrossProcessWindowGuard {
        named_mutex,
        _process_guard: process_guard,
    }
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetGuiResources(hprocess: HANDLE, uiflags: u32) -> u32;
}

const K_WM_APP_TEST_UIA_MUTATION: u32 = WM_APP + 75;

struct UiaTestHost {
    owner_state: Arc<UiaOwnerState>,
    root_provider: Option<IRawElementProviderSimple>,
}

unsafe extern "system" fn uia_test_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: `GWLP_USERDATA` points to `UiaTestHost` owned by the test until window destruction.
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const UiaTestHost;
        if let Some(host) = ptr.as_ref()
            && msg == WM_GETOBJECT
            && let Some(root) = host.root_provider.as_ref()
            && let Some(res) =
                handle_wm_getobject(hwnd, msg, wparam, lparam, &host.owner_state, root)
        {
            return res;
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

fn create_positioned_uia_test_hwnd(x: i32, y: i32, w: i32, h: i32) -> OwnedHwnd {
    let class_name = to_wide_null("FastFilesTestUiaHostWnd");
    // SAFETY: Querying process module handle.
    let instance = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    let wc = WNDCLASSW {
        lpfnWndProc: Some(uia_test_wnd_proc),
        hInstance: instance.into(),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    // SAFETY: Registering test window class once per process.
    unsafe {
        let _ = RegisterClassW(&wc);
    }
    let title = to_wide_null("UiaHost");
    // SAFETY: Creating hidden test window at `(x, y)` so `ClientToScreen` returns live coordinates.
    let raw = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            x,
            y,
            w,
            h,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .expect("CreateWindowExW UiaHost")
    };
    OwnedHwnd::from_raw(raw).expect("valid OwnedHwnd")
}

struct MockUiaSurface {
    geom: UiaViewGeometry,
    items: Vec<UiaItemInfo>,
    search_items: Vec<(UiaSearchResultInfo, ScreenRect)>,
    events: Vec<String>,
}

impl UiaSurface for MockUiaSurface {
    fn uia_geometry(&self) -> UiaViewGeometry {
        self.geom
    }

    fn uia_pane_count(&self) -> usize {
        1
    }

    fn uia_column_count(&self, _pane: usize) -> usize {
        1
    }

    fn uia_column_info_of(&self, _pane: usize, _col: usize) -> UiaColumnInfo {
        UiaColumnInfo {
            path: r"C:\TestWork".to_owned(),
            display_path: r"C:\TestWork".to_owned(),
            item_count: self.items.len(),
            status: UiaColumnStatus::Current,
            status_text: "2 items".to_owned(),
        }
    }

    fn uia_item_info_of(&self, _pane: usize, _col: usize, row: usize) -> UiaItemInfo {
        self.items[row].clone()
    }

    fn uia_focused_row(&self, _pane: usize, _column: usize) -> Option<usize> {
        self.items.iter().position(|i| i.focused)
    }

    fn uia_select_item(&mut self, pane: usize, col: usize, row: usize) {
        for (i, item) in self.items.iter_mut().enumerate() {
            item.selected = i == row;
        }
        self.events.push(format!("select:{pane}:{col}:{row}"));
    }

    fn uia_toggle_item(&mut self, pane: usize, col: usize, row: usize) {
        if let Some(it) = self.items.get_mut(row) {
            it.selected = !it.selected;
        }
        self.events.push(format!("toggle:{pane}:{col}:{row}"));
    }

    fn uia_activate_item(&mut self, pane: usize, col: usize, row: usize) {
        self.events.push(format!("invoke:{pane}:{col}:{row}"));
    }

    fn uia_scroll_item_into_view(&mut self, pane: usize, col: usize, row: usize) {
        self.events.push(format!("scroll:{pane}:{col}:{row}"));
    }

    fn uia_search_visible(&self) -> bool {
        !self.search_items.is_empty()
    }

    fn uia_search_result_count(&self) -> usize {
        self.search_items.len()
    }

    fn uia_search_result_info_of(&self, index: usize) -> UiaSearchResultInfo {
        self.search_items[index].0.clone()
    }

    fn uia_search_result_rect(&self, index: usize) -> Option<ScreenRect> {
        Some(self.search_items[index].1)
    }

    fn uia_search_result_offscreen(&self, _index: usize) -> bool {
        false
    }
}

fn read_safearray_i32(psa: *const SAFEARRAY) -> Vec<i32> {
    if psa.is_null() {
        return Vec::new();
    }
    // SAFETY: Reading 1D `VT_I4` SAFEARRAY returned from `GetRuntimeId`.
    unsafe {
        let lb = SafeArrayGetLBound(psa, 1).expect("lbound");
        let ub = SafeArrayGetUBound(psa, 1).expect("ubound");
        let mut out = Vec::new();
        for idx in lb..=ub {
            let mut val = 0i32;
            SafeArrayGetElement(psa, &raw const idx, (&raw mut val).cast()).expect("get element");
            out.push(val);
        }
        out
    }
}

#[test]
fn uia_bridge_live_com_navigation_physical_bounds_invoke_and_retirement() {
    let _win_guard = acquire_ui_test_window_guard();
    let hwnd_guard = create_positioned_uia_test_hwnd(150, 140, 800, 600);
    let hwnd = hwnd_guard.as_raw();

    let owner_state = Arc::new(UiaOwnerState::new());
    let dpi_scale = 1.5_f32;
    let snapshot = Arc::new(UiaTreeSnapshot::new(
        hwnd,
        Arc::clone(&owner_state),
        dpi_scale,
    ));
    let channel = Arc::new(UiaMutationChannel::new(hwnd, K_WM_APP_TEST_UIA_MUTATION));
    let advised = Arc::new(UiaAdvisedEvents::new());
    let mut router = UiaEventRouter::new();
    bind_uia_event_router(
        &mut router,
        Arc::clone(&snapshot) as Arc<dyn UiaProviderModel>,
        Arc::clone(&channel),
        Arc::clone(&advised),
    );

    let mut surface = MockUiaSurface {
        geom: UiaViewGeometry {
            origin_x_dip: 10.0,
            origin_y_dip: 20.0,
            width_dip: 780.0,
            height_dip: 560.0,
            dpi_scale,
            keyboard_focus: true,
            ..Default::default()
        },
        items: vec![
            UiaItemInfo {
                name: "alpha.txt".to_owned(),
                full_path: r"C:\TestWork\alpha.txt".to_owned(),
                volume_row_id: 1,
                file_id_low: 10,
                selected: true,
                focused: true,
                ..Default::default()
            },
            UiaItemInfo {
                name: "SubFolder".to_owned(),
                is_directory: true,
                full_path: r"C:\TestWork\SubFolder".to_owned(),
                volume_row_id: 1,
                file_id_low: 11,
                selected: false,
                focused: false,
                ..Default::default()
            },
        ],
        search_items: vec![(
            UiaSearchResultInfo {
                name: "match.rs".to_owned(),
                folder: r"C:\TestWork".to_owned(),
                volume_id: 1,
                id: 99,
                full_path: r"C:\TestWork\match.rs".to_owned(),
                ..Default::default()
            },
            // Physical pixel rect inside surface at 1.5x DPI -> DIPs (20, 40, 220, 70).
            ScreenRect {
                left: 30,
                top: 60,
                right: 330,
                bottom: 105,
            },
        )],
        events: Vec::new(),
    };

    snapshot.sync_from_uia_surface(&surface, RectF::new(0.0, 0.0, 800.0, 600.0));

    let root_com: IRawElementProviderSimple = UiaRootProvider::new(
        Arc::clone(&snapshot) as Arc<dyn UiaProviderModel>,
        Arc::clone(&channel),
        Arc::clone(&advised),
    )
    .into();

    let host_state = Box::new(UiaTestHost {
        owner_state: Arc::clone(&owner_state),
        root_provider: Some(root_com.clone()),
    });
    let host_ptr: *const UiaTestHost = &*host_state;
    // SAFETY: `host_state` outlives `hwnd_guard` (`SetWindowLongPtrW` cleared before drop).
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, host_ptr as isize);
    }

    let mut client_origin = POINT { x: 0, y: 0 };
    // SAFETY: Querying client-to-screen origin on live test HWND.
    unsafe {
        let _ = ClientToScreen(hwnd, &mut client_origin);
    }

    // SAFETY: Exercising live COM UIA provider interfaces on the test thread.
    unsafe {
        // 1. WM_GETOBJECT returns non-zero LRESULT for UiaRootObjectId.
        let wm_res = windows::Win32::UI::WindowsAndMessaging::SendMessageW(
            hwnd,
            WM_GETOBJECT,
            Some(WPARAM(0)),
            Some(LPARAM(UiaRootObjectId as isize)),
        );
        assert_ne!(wm_res.0, 0, "WM_GETOBJECT must return UIA provider handle");

        // 2. Fragment navigation: Root -> Browse Column -> alpha.txt <-> SubFolder.
        let root_frag_root: IRawElementProviderFragmentRoot =
            root_com.cast().expect("FragmentRoot");
        let root_frag: IRawElementProviderFragment = root_com.cast().expect("Fragment");

        let col_frag = root_frag
            .Navigate(NavigateDirection_FirstChild)
            .expect("Browse Column");
        let search_list_frag = root_frag
            .Navigate(NavigateDirection_LastChild)
            .expect("Search Results container");

        let alpha_frag = col_frag
            .Navigate(NavigateDirection_FirstChild)
            .expect("alpha.txt");
        let sub_frag = alpha_frag
            .Navigate(NavigateDirection_NextSibling)
            .expect("SubFolder");
        assert!(sub_frag.Navigate(NavigateDirection_NextSibling).is_err());
        let back_alpha = sub_frag
            .Navigate(NavigateDirection_PreviousSibling)
            .expect("previous sibling");
        let back_col = back_alpha
            .Navigate(NavigateDirection_Parent)
            .expect("parent column");
        let col_simple: IRawElementProviderSimple = back_col.cast().expect("col simple");
        assert_eq!(
            col_simple
                .GetPropertyValue(UIA_NamePropertyId)
                .expect("col name")
                .to_string(),
            r"C:\TestWork"
        );

        let frag_root_from_child = alpha_frag.FragmentRoot().expect("FragmentRoot");
        let frag_root_simple: IRawElementProviderSimple =
            frag_root_from_child.cast().expect("root simple");
        assert_eq!(
            frag_root_simple
                .GetPropertyValue(UIA_NamePropertyId)
                .expect("root name")
                .to_string(),
            "FastFiles"
        );

        // 3. Runtime IDs & properties & selection/expand/invoke patterns.
        let rid_psa = alpha_frag.GetRuntimeId().expect("GetRuntimeId");
        let rid_parts = read_safearray_i32(rid_psa);
        let _ = SafeArrayDestroy(rid_psa);
        assert_eq!(rid_parts.len(), 6);
        assert_eq!(rid_parts[0], UiaAppendRuntimeId as i32);

        let sub_simple: IRawElementProviderSimple = sub_frag.cast().expect("sub simple");
        assert_eq!(
            sub_simple
                .GetPropertyValue(UIA_ControlTypePropertyId)
                .expect("control type")
                .to_string(),
            UIA_ListItemControlTypeId.0.to_string()
        );

        let sel_container: ISelectionProvider = col_frag.cast().expect("ISelectionProvider");
        assert!(sel_container.CanSelectMultiple().expect("multi").as_bool());
        let sel_arr = sel_container.GetSelection().expect("GetSelection");
        let sel_lb = SafeArrayGetLBound(sel_arr, 1).expect("sel lb");
        let sel_ub = SafeArrayGetUBound(sel_arr, 1).expect("sel ub");
        assert_eq!(sel_ub - sel_lb + 1, 1);
        let _ = SafeArrayDestroy(sel_arr);

        let sub_expand: IExpandCollapseProvider = sub_frag.cast().expect("IExpandCollapseProvider");
        assert_eq!(
            sub_expand.ExpandCollapseState().expect("state"),
            ExpandCollapseState_Collapsed
        );

        // 4. Physical-pixel BoundingRectangle at 1.5x DPI + ElementProviderFromPoint + GetFocus.
        let search_item = search_list_frag
            .Navigate(NavigateDirection_FirstChild)
            .expect("search item");
        let search_bounds = search_item.BoundingRectangle().expect("BoundingRectangle");
        assert!(
            (search_bounds.left - (f64::from(client_origin.x) + 30.0)).abs() < 0.01,
            "left={} expected={}",
            search_bounds.left,
            f64::from(client_origin.x) + 30.0
        );
        assert!(
            (search_bounds.top - (f64::from(client_origin.y) + 60.0)).abs() < 0.01,
            "top={} expected={}",
            search_bounds.top,
            f64::from(client_origin.y) + 60.0
        );
        assert!((search_bounds.width - 300.0).abs() < 0.01);
        assert!((search_bounds.height - 45.0).abs() < 0.01);

        let hit = root_frag_root
            .ElementProviderFromPoint(
                search_bounds.left + search_bounds.width * 0.5,
                search_bounds.top + search_bounds.height * 0.5,
            )
            .expect("ElementProviderFromPoint");
        let hit_simple: IRawElementProviderSimple = hit.cast().expect("hit simple");
        assert_eq!(
            hit_simple
                .GetPropertyValue(UIA_NamePropertyId)
                .expect("hit name")
                .to_string(),
            "match.rs"
        );

        let focused = root_frag_root.GetFocus().expect("GetFocus");
        let focused_simple: IRawElementProviderSimple = focused.cast().expect("focused simple");
        assert_eq!(
            focused_simple
                .GetPropertyValue(UIA_NamePropertyId)
                .expect("focus name")
                .to_string(),
            "alpha.txt"
        );

        // 5. AdviseEvents + Invoke/Select/Scroll marshaled via PostMessageW -> UiaSurface dispatch.
        let advise: IRawElementProviderAdviseEvents = root_com.cast().expect("AdviseEvents");
        advise
            .AdviseEventAdded(UIA_AutomationFocusChangedEventId, std::ptr::null())
            .expect("AdviseEventAdded");
        assert!(advised.is_advised(UIA_AutomationFocusChangedEventId.0));
        advise
            .AdviseEventRemoved(UIA_AutomationFocusChangedEventId, std::ptr::null())
            .expect("AdviseEventRemoved");
        assert!(!advised.is_advised(UIA_AutomationFocusChangedEventId.0));

        let sub_sel: ISelectionItemProvider = sub_frag.cast().expect("ISelectionItemProvider");
        sub_sel.Select().expect("Select");
        let sub_inv: IInvokeProvider = sub_frag.cast().expect("IInvokeProvider");
        sub_inv.Invoke().expect("Invoke");
        let sub_scroll: IScrollItemProvider = sub_frag.cast().expect("IScrollItemProvider");
        sub_scroll.ScrollIntoView().expect("ScrollIntoView");

        // Verify `PostMessageW` posted `K_WM_APP_TEST_UIA_MUTATION` onto `hwnd`'s message queue.
        let mut msg = MSG::default();
        assert!(
            PeekMessageW(
                &mut msg,
                Some(hwnd),
                K_WM_APP_TEST_UIA_MUTATION,
                K_WM_APP_TEST_UIA_MUTATION,
                PM_REMOVE,
            )
            .as_bool(),
            "UiaMutationChannel must post wake message to HWND"
        );

        let drained = channel.drain();
        assert_eq!(drained.len(), 3);
        for m in drained {
            if let UiaQueuedMutation::Browse(req) = m {
                assert!(surface.uia_dispatch_browse_action(&req));
            } else {
                panic!("Expected Browse mutation");
            }
        }
        assert_eq!(
            surface.events,
            vec!["select:0:0:1", "invoke:0:0:1", "scroll:0:0:1"]
        );

        // Fire post-lock router notification (no-op or safe raise).
        router.notify(&UiaEventNotification {
            kind: UiaEventKind::Invoked,
            pane: 0,
            column: 0,
            row: 1,
            ..Default::default()
        });

        // 6. Stale element check after tree replacement -> UIA_E_ELEMENTNOTAVAILABLE.
        let alpha_simple: IRawElementProviderSimple = alpha_frag.cast().expect("alpha simple");
        surface.items.remove(0);
        snapshot.sync_from_uia_surface(&surface, RectF::new(0.0, 0.0, 800.0, 600.0));
        let stale_err = alpha_simple
            .GetPropertyValue(UIA_NamePropertyId)
            .expect_err("stale item must return UIA_E_ELEMENTNOTAVAILABLE");
        assert_eq!(stale_err.code(), K_UIA_E_ELEMENTNOTAVAILABLE);

        // 7. Disconnect & retire owner_state -> all COM calls return UIA_E_ELEMENTNOTAVAILABLE.
        disconnect_uia_provider(&owner_state, Some(&root_com));
        assert_eq!(
            root_com
                .GetPropertyValue(UIA_NamePropertyId)
                .expect_err("retired root GetPropertyValue")
                .code(),
            K_UIA_E_ELEMENTNOTAVAILABLE
        );
        assert_eq!(
            sub_inv.Invoke().expect_err("retired child Invoke").code(),
            K_UIA_E_ELEMENTNOTAVAILABLE
        );
        assert_eq!(
            sub_frag
                .BoundingRectangle()
                .expect_err("retired child BoundingRectangle")
                .code(),
            K_UIA_E_ELEMENTNOTAVAILABLE
        );
        assert!(
            handle_wm_getobject(
                hwnd,
                WM_GETOBJECT,
                WPARAM(0),
                LPARAM(UiaRootObjectId as isize),
                &owner_state,
                &root_com,
            )
            .is_none(),
            "WM_GETOBJECT must return None after retirement"
        );

        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
    }
    drop(host_state);
    drop(hwnd_guard);
    let _ = uia_hash_str("cleanup");
}

#[test]
fn owned_message_drain_on_real_hwnd_preserves_wm_quit_and_frees_payloads() {
    let _win_guard = acquire_ui_test_window_guard();
    let handle = std::thread::spawn(|| {
        let hwnd_guard = create_positioned_uia_test_hwnd(0, 0, 200, 200);
        let hwnd = hwnd_guard.as_raw();
        let msg_id = WM_APP + 123;
        let freed_count = Arc::new(Mutex::new(Vec::new()));

        struct Payload(usize, Arc<Mutex<Vec<usize>>>);
        impl Drop for Payload {
            fn drop(&mut self) {
                self.1.lock().push(self.0);
            }
        }

        // SAFETY: Posting owned payloads + WM_QUIT and draining via `drain_owned_messages_on_destroy`.
        unsafe {
            let mut msg = MSG::default();
            let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);

            let p1 = Box::into_raw(Box::new(Payload(1, Arc::clone(&freed_count))));
            let p2 = Box::into_raw(Box::new(Payload(2, Arc::clone(&freed_count))));
            PostMessageW(Some(hwnd), msg_id, WPARAM(0), LPARAM(p1 as isize)).expect("post p1");
            PostQuitMessage(77);
            PostMessageW(Some(hwnd), msg_id, WPARAM(0), LPARAM(p2 as isize)).expect("post p2");

            drain_owned_messages_on_destroy(hwnd, msg_id, |m| {
                drop(Box::from_raw(m.lParam.0 as *mut Payload));
            });

            assert_eq!(*freed_count.lock(), vec![1, 2]);

            let mut quit_msg: Option<MSG> = None;
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    quit_msg = Some(msg);
                    break;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let quit_msg =
                quit_msg.expect("WM_QUIT must be preserved after drain_owned_messages_on_destroy");
            assert_eq!(quit_msg.message, WM_QUIT);
            assert_eq!(quit_msg.wParam.0, 77);
        }
        drop(hwnd_guard);
    });
    handle.join().expect("drain thread join");
}

fn run_window_shell_smoke_cycle() -> (u32, u32) {
    // SAFETY: Querying process GDI handle count before creating WindowShell.
    let gdi_before = unsafe { GetGuiResources(GetCurrentProcess(), K_GR_GDIOBJECTS) };
    let ole = OleInitGuard::new().expect("OleInitialize");

    let hwnd = WindowShell::create(Some("Home"), SW_HIDE.0).expect("WindowShell::create");
    // SAFETY: Checking valid HWND on creating thread.
    assert!(unsafe { IsWindow(Some(hwnd)).as_bool() });

    // SAFETY: Exercising WM_NCCALCSIZE, WM_PAINT (chrome geometry), WM_NCHITTEST (HTMAXBUTTON),
    // WM_NCMOUSEMOVE, WM_GETOBJECT, and WM_CLOSE teardown on the hidden WindowShell HWND.
    unsafe {
        let mut client_rc = RECT::default();
        GetClientRect(hwnd, &raw mut client_rc).expect("GetClientRect");
        let w = (client_rc.right - client_rc.left).max(800);
        let h = (client_rc.bottom - client_rc.top).max(600);
        let size_lp = ((h as usize & 0xFFFF) << 16) | (w as usize & 0xFFFF);
        let _ = windows::Win32::UI::WindowsAndMessaging::SendMessageW(
            hwnd,
            WM_SIZE,
            Some(WPARAM(0)),
            Some(LPARAM(size_lp as isize)),
        );
        let _ = windows::Win32::UI::WindowsAndMessaging::SendMessageW(
            hwnd,
            WM_PAINT,
            Some(WPARAM(0)),
            Some(LPARAM(0)),
        );

        // 1. Verify WM_NCCALCSIZE preserves top coordinate when not maximized.
        let mut nc_params = NCCALCSIZE_PARAMS {
            rgrc: [
                RECT {
                    left: 100,
                    top: 100,
                    right: 1100,
                    bottom: 800,
                },
                RECT::default(),
                RECT::default(),
            ],
            lppos: std::ptr::null_mut(),
        };
        let nc_res = windows::Win32::UI::WindowsAndMessaging::SendMessageW(
            hwnd,
            WM_NCCALCSIZE,
            Some(WPARAM(1)),
            Some(LPARAM((&raw mut nc_params) as isize)),
        );
        assert_eq!(nc_res.0, 0);
        assert_eq!(nc_params.rgrc[0].top, 100);

        // 2. Verify WM_NCHITTEST returns HTMAXBUTTON over the custom maximize button.
        let scale = dpi_scale_for_window(hwnd).max(1.0);
        let client_w_dip = w as f32 / scale;
        // Caption buttons are 46 DIP wide on the right of the tab bar: [min][max][close].
        let max_btn_x_px = ((client_w_dip - 46.0 * 1.5) * scale).round() as i32;
        let max_btn_y_px = (18.0 * scale).round() as i32;
        let mut screen_pt = POINT {
            x: max_btn_x_px,
            y: max_btn_y_px,
        };
        let _ = ClientToScreen(hwnd, &raw mut screen_pt);
        let ht_lparam =
            (((screen_pt.y as i16 as u16) as usize) << 16) | ((screen_pt.x as i16 as u16) as usize);
        let ht_res = windows::Win32::UI::WindowsAndMessaging::SendMessageW(
            hwnd,
            WM_NCHITTEST,
            Some(WPARAM(0)),
            Some(LPARAM(ht_lparam as isize)),
        );
        assert_eq!(
            ht_res.0 as u32, HTMAXBUTTON,
            "Maximize button region must hit-test as HTMAXBUTTON for Win11 Snap Layouts"
        );

        // 3. Verify WM_NCMOUSEMOVE on HTMAXBUTTON is handled cleanly without panic/error.
        let _ = windows::Win32::UI::WindowsAndMessaging::SendMessageW(
            hwnd,
            WM_NCMOUSEMOVE,
            Some(WPARAM(HTMAXBUTTON as usize)),
            Some(LPARAM(ht_lparam as isize)),
        );

        // 4. Verify WM_GETOBJECT returns live UIA root provider.
        let uia_res = windows::Win32::UI::WindowsAndMessaging::SendMessageW(
            hwnd,
            WM_GETOBJECT,
            Some(WPARAM(0)),
            Some(LPARAM(UiaRootObjectId as isize)),
        );
        assert_ne!(
            uia_res.0, 0,
            "WindowShell WM_GETOBJECT must return provider"
        );

        // 5. Close window and pump message loop until PostQuitMessage(0) terminates it.
        let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut quit_received = false;
        let mut msg = MSG::default();
        loop {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    quit_received = true;
                    break;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if quit_received {
                break;
            }
            let now = Instant::now();
            assert!(
                now < deadline,
                "Timed out waiting for WindowShell WM_QUIT teardown"
            );
            let wait_ms = deadline
                .saturating_duration_since(now)
                .as_millis()
                .clamp(1, 50) as u32;
            // SAFETY: Waiting on the current thread's message queue until WM_QUIT arrives.
            let _ = MsgWaitForMultipleObjects(None, false, wait_ms, QS_ALLINPUT);
        }

        assert!(
            !IsWindow(Some(hwnd)).as_bool(),
            "HWND must be destroyed after WM_CLOSE"
        );
    }

    drop(ole);
    // SAFETY: Querying process GDI handle count after complete WindowShell + OleInitGuard teardown.
    let gdi_after = unsafe { GetGuiResources(GetCurrentProcess(), K_GR_GDIOBJECTS) };
    (gdi_before, gdi_after)
}

#[test]
fn window_shell_hwnd_smoke_nccalcsize_htmaxbutton_uia_and_zero_leak_teardown() {
    let _win_guard = acquire_ui_test_window_guard();
    let handle = std::thread::spawn(|| {
        // Cycle 1 warms process-wide D2D/DWrite/uxtheme/COM caches.
        let _ = run_window_shell_smoke_cycle();
        // Cycle 2 verifies steady-state GDI object count returns cleanly without leaks.
        let (gdi_before, gdi_after) = run_window_shell_smoke_cycle();
        assert!(
            gdi_after <= gdi_before + 4,
            "Unexpected GDI resource growth across second WindowShell cycle: before={gdi_before}, after={gdi_after}"
        );
        let _ = AtomicBool::new(false).load(Ordering::Relaxed);
    });
    handle.join().expect("WindowShell smoke thread join");
}

fn find_thread_window_by_class(target_class: &str) -> Option<HWND> {
    struct SearchState<'a> {
        target_class: &'a str,
        found: Option<HWND>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points to stack-pinned `SearchState` for the duration of `EnumThreadWindows`.
        let st = unsafe { &mut *(lparam.0 as *mut SearchState<'_>) };
        let mut buf = [0u16; 128];
        // SAFETY: `hwnd` is enumerated by Win32 `EnumThreadWindows`.
        let len = unsafe { GetClassNameW(hwnd, &mut buf) };
        if len > 0 && from_wide(&buf[..len as usize]) == st.target_class {
            st.found = Some(hwnd);
            return BOOL::from(false);
        }
        BOOL::from(true)
    }

    let mut state = SearchState {
        target_class,
        found: None,
    };
    // SAFETY: Querying current thread ID and enumerating its top-level windows synchronously.
    unsafe {
        let tid = GetCurrentThreadId();
        let _ = EnumThreadWindows(tid, Some(enum_proc), LPARAM((&raw mut state) as isize));
    }
    state.found
}

fn pump_current_thread_messages() {
    let mut msg = MSG::default();
    // SAFETY: Draining queued messages on the current test thread.
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

#[test]
fn handle_message_filter_rejects_secondary_windows_without_crash() {
    let _win_guard = acquire_ui_test_window_guard();
    let dir = tempfile::tempdir().expect("tempdir");
    let sample = dir.path().join("sample.txt");
    std::fs::write(&sample, "quick look regression sample\n").expect("write sample");
    let sample_str = sample.to_string_lossy().into_owned();

    let handle = std::thread::spawn(move || {
        let _ole = OleInitGuard::new().expect("OleInitialize");
        let owner = create_positioned_uia_test_hwnd(40, 40, 900, 680);
        let owner_hwnd = owner.as_raw();

        let mut palette = CommandPalette::new(BridgeHwnd(owner_hwnd.0 as isize), Box::new(|_| {}));
        palette.show(BridgeCommandContext {
            in_folder_view: true,
            has_selection: true,
            selection_count: 1,
            ..Default::default()
        });

        let mut settings = SettingsDialog::new(BridgeHwnd(owner_hwnd.0 as isize));
        settings.show();

        let mut quick_look = QuickLookWindow::new();
        assert!(quick_look.show(owner_hwnd, vec![sample_str], 0, true, 1024 * 1024));
        pump_current_thread_messages();

        let palette_hwnd = find_thread_window_by_class("FastFilesCommandPaletteFrame")
            .expect("CommandPalette HWND");
        let settings_hwnd =
            find_thread_window_by_class("FastFilesSettingsDialog").expect("SettingsDialog HWND");
        let quick_look_hwnd =
            find_thread_window_by_class("FastFilesQuickLookWindow").expect("QuickLookWindow HWND");

        let edit_cls = to_wide_null("EDIT");
        // SAFETY: Querying child `EDIT` control inside `CommandPalette`.
        let palette_edit = unsafe {
            FindWindowExW(
                Some(palette_hwnd),
                None,
                PCWSTR(edit_cls.as_ptr()),
                PCWSTR::null(),
            )
            .unwrap_or_default()
        };
        assert!(!palette_edit.0.is_null());

        for secondary_hwnd in [
            owner_hwnd,
            palette_hwnd,
            palette_edit,
            settings_hwnd,
            quick_look_hwnd,
        ] {
            assert!(
                !WindowShell::is_shell_window(secondary_hwnd),
                "Secondary/non-shell HWND must never pass is_shell_window"
            );
            for vk in [VK_F5, VK_F4, VK_RETURN, VK_ESCAPE] {
                let msg = MSG {
                    hwnd: secondary_hwnd,
                    message: WM_KEYDOWN,
                    wParam: WPARAM(usize::from(vk.0)),
                    lParam: LPARAM(0),
                    ..Default::default()
                };
                assert!(
                    !WindowShell::handle_message_filter(secondary_hwnd, &msg),
                    "handle_message_filter must safely return false for non-shell HWND"
                );
            }
        }

        quick_look.close();
        settings.hide();
        palette.hide();
        pump_current_thread_messages();
        drop(quick_look);
        drop(settings);
        drop(palette);
        drop(owner);
        pump_current_thread_messages();
    });
    handle.join().expect("secondary windows thread join");
}

#[test]
fn uia_snapshot_leaf_priority_when_leaves_inserted_before_parents() {
    let _win_guard = acquire_ui_test_window_guard();
    let hwnd_guard = create_positioned_uia_test_hwnd(120, 100, 800, 600);
    let hwnd = hwnd_guard.as_raw();

    let owner_state = Arc::new(UiaOwnerState::new());
    let snapshot = Arc::new(UiaTreeSnapshot::new(hwnd, Arc::clone(&owner_state), 1.0));
    let channel = Arc::new(UiaMutationChannel::new(hwnd, K_WM_APP_TEST_UIA_MUTATION));
    let advised = Arc::new(UiaAdvisedEvents::new());

    let root_key = UiaNodeKey::root();
    let file_root_key = UiaNodeKey::new(UiaSurfaceNamespace::Browse, uia_hash_str("filelist"), 0);
    let file_leaf_key = UiaNodeKey::new(UiaSurfaceNamespace::Browse, uia_hash_str("filelist"), 1);
    let home_pane_key = UiaNodeKey::new(UiaSurfaceNamespace::Home, uia_hash_str("homepane"), 0);
    let home_leaf_key = UiaNodeKey::new(UiaSurfaceNamespace::Home, uia_hash_str("homepane"), 1);

    let root_desc = UiaNodeDescriptor {
        key: root_key,
        control_type: UIA_WindowControlTypeId.0,
        name: "FastFiles".to_owned(),
        automation_id: "FastFiles.Root".to_owned(),
        bounds_dip: RectF::new(0.0, 0.0, 800.0, 600.0),
        children: vec![file_root_key, home_pane_key],
        ..Default::default()
    };

    // Deliberately insert leaf nodes BEFORE their parent containers in `extra_nodes`.
    let extra_nodes = vec![
        UiaNodeDescriptor {
            key: file_leaf_key,
            control_type: UIA_ListItemControlTypeId.0,
            name: "FileItem0".to_owned(),
            automation_id: "FileList.Item.0".to_owned(),
            bounds_dip: RectF::new(20.0, 30.0, 220.0, 60.0),
            parent: Some(file_root_key),
            action_binding: UiaActionBinding::NodeOnly,
            ..Default::default()
        },
        UiaNodeDescriptor {
            key: file_root_key,
            control_type: UIA_ListControlTypeId.0,
            name: "FileList".to_owned(),
            automation_id: "FileList.Root".to_owned(),
            bounds_dip: RectF::new(0.0, 0.0, 300.0, 500.0),
            parent: Some(root_key),
            children: vec![file_leaf_key],
            action_binding: UiaActionBinding::NodeOnly,
            ..Default::default()
        },
        UiaNodeDescriptor {
            key: home_leaf_key,
            control_type: UIA_ListItemControlTypeId.0,
            name: "HomeItem0".to_owned(),
            automation_id: "Home.Item.0.0".to_owned(),
            bounds_dip: RectF::new(340.0, 40.0, 520.0, 90.0),
            parent: Some(home_pane_key),
            action_binding: UiaActionBinding::NodeOnly,
            ..Default::default()
        },
        UiaNodeDescriptor {
            key: home_pane_key,
            control_type: UIA_ListControlTypeId.0,
            name: "Home".to_owned(),
            automation_id: "Home.Pane.0".to_owned(),
            bounds_dip: RectF::new(300.0, 0.0, 780.0, 500.0),
            parent: Some(root_key),
            children: vec![home_leaf_key],
            action_binding: UiaActionBinding::NodeOnly,
            ..Default::default()
        },
    ];
    snapshot.replace_tree(1.0, root_desc, extra_nodes, None);

    // 1. Direct DIP hit-test must prefer deeper/smaller leaf over container even though leaf came first.
    assert_eq!(
        snapshot.node_from_client_dip(60.0, 45.0),
        Some(file_leaf_key)
    );
    assert_eq!(
        snapshot.node_from_client_dip(400.0, 65.0),
        Some(home_leaf_key)
    );

    // 2. Live COM `ElementProviderFromPoint` must also return the leaf AutomationId.
    let mut origin = POINT { x: 0, y: 0 };
    // SAFETY: Querying client-to-screen origin on live test HWND.
    unsafe {
        let _ = ClientToScreen(hwnd, &mut origin);
    }
    let root_com: IRawElementProviderFragmentRoot =
        UiaRootProvider::new(snapshot, channel, advised).into();
    // SAFETY: Calling COM `ElementProviderFromPoint` and reading `UIA_AutomationIdPropertyId`.
    unsafe {
        let hit_file: IRawElementProviderSimple = root_com
            .ElementProviderFromPoint(f64::from(origin.x) + 60.0, f64::from(origin.y) + 45.0)
            .expect("hit FileList.Item.0")
            .cast()
            .expect("simple");
        assert_eq!(
            hit_file
                .GetPropertyValue(UIA_AutomationIdPropertyId)
                .expect("AutomationId")
                .to_string(),
            "FileList.Item.0"
        );

        let hit_home: IRawElementProviderSimple = root_com
            .ElementProviderFromPoint(f64::from(origin.x) + 400.0, f64::from(origin.y) + 65.0)
            .expect("hit Home.Item.0.0")
            .cast()
            .expect("simple");
        assert_eq!(
            hit_home
                .GetPropertyValue(UIA_AutomationIdPropertyId)
                .expect("AutomationId")
                .to_string(),
            "Home.Item.0.0"
        );
    }

    owner_state.retire();
    drop(hwnd_guard);
}

#[test]
fn command_palette_keyboard_navigation_from_focused_edit_subclass() {
    let _win_guard = acquire_ui_test_window_guard();
    let handle = std::thread::spawn(|| {
        let owner = create_positioned_uia_test_hwnd(80, 80, 900, 680);
        // SAFETY: Making owner visible & foreground before showing `CommandPalette` ensures
        // Windows grants keyboard activation to the popup without immediate `WA_INACTIVE`.
        unsafe {
            let _ = ShowWindow(owner.as_raw(), SW_SHOW);
            let _ = SetForegroundWindow(owner.as_raw());
        }
        pump_current_thread_messages();
        let executed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let exec_cb = Arc::clone(&executed);

        let mut palette = CommandPalette::new(
            BridgeHwnd(owner.as_raw().0 as isize),
            Box::new(move |cmd_id| {
                exec_cb.lock().push(cmd_id.to_owned());
            }),
        );
        let ctx = BridgeCommandContext {
            in_folder_view: true,
            has_selection: true,
            selection_count: 1,
            can_go_back: true,
            can_paste: true,
            ..Default::default()
        };
        palette.show(ctx.clone());
        pump_current_thread_messages();
        assert!(palette.is_visible());

        let frame_hwnd = find_thread_window_by_class("FastFilesCommandPaletteFrame")
            .expect("CommandPalette frame HWND");
        let edit_cls = to_wide_null("EDIT");
        let lb_cls = to_wide_null("LISTBOX");
        // SAFETY: Locating `CommandPalette` child `EDIT` and `LISTBOX` HWNDs.
        let (edit_hwnd, list_hwnd) = unsafe {
            let ed = FindWindowExW(
                Some(frame_hwnd),
                None,
                PCWSTR(edit_cls.as_ptr()),
                PCWSTR::null(),
            )
            .expect("palette EDIT");
            let lb = FindWindowExW(
                Some(frame_hwnd),
                None,
                PCWSTR(lb_cls.as_ptr()),
                PCWSTR::null(),
            )
            .expect("palette LISTBOX");
            (ed, lb)
        };

        // SAFETY: Driving `VK_DOWN`, `VK_UP`, `VK_RETURN`, and `VK_ESCAPE` directly through the
        // subclassed `EDIT` control (`K_EDIT_SUBCLASS_ID`) and reading `LISTBOX` selection state.
        unsafe {
            let count = SendMessageW(list_hwnd, LB_GETCOUNT, Some(WPARAM(0)), Some(LPARAM(0))).0;
            assert!(
                count >= 3,
                "Expected at least 3 baseline palette commands, got {count}"
            );
            assert_eq!(
                SendMessageW(list_hwnd, LB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0,
                0
            );

            let _ = SendMessageW(
                edit_hwnd,
                WM_KEYDOWN,
                Some(WPARAM(usize::from(VK_DOWN.0))),
                Some(LPARAM(0)),
            );
            assert_eq!(
                SendMessageW(list_hwnd, LB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0,
                1
            );

            let _ = SendMessageW(
                edit_hwnd,
                WM_KEYDOWN,
                Some(WPARAM(usize::from(VK_DOWN.0))),
                Some(LPARAM(0)),
            );
            assert_eq!(
                SendMessageW(list_hwnd, LB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0,
                2
            );

            let _ = SendMessageW(
                edit_hwnd,
                WM_KEYDOWN,
                Some(WPARAM(usize::from(VK_UP.0))),
                Some(LPARAM(0)),
            );
            assert_eq!(
                SendMessageW(list_hwnd, LB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0,
                1
            );

            // `VK_RETURN` on `EDIT` executes the highlighted item and dismisses palette.
            let _ = SendMessageW(
                edit_hwnd,
                WM_KEYDOWN,
                Some(WPARAM(usize::from(VK_RETURN.0))),
                Some(LPARAM(0)),
            );
            assert!(!palette.is_visible());
            assert_eq!(executed.lock().len(), 1);

            // Re-show and send `VK_ESCAPE` to `EDIT`: hides without executing a second command.
            palette.show(ctx);
            pump_current_thread_messages();
            assert!(palette.is_visible());

            let _ = SendMessageW(
                edit_hwnd,
                WM_KEYDOWN,
                Some(WPARAM(usize::from(VK_ESCAPE.0))),
                Some(LPARAM(0)),
            );
            assert!(!palette.is_visible());
            assert_eq!(executed.lock().len(), 1);
        }

        drop(palette);
        drop(owner);
        pump_current_thread_messages();
    });
    handle.join().expect("palette keyboard nav thread join");
}

#[test]
fn uia_t1_t3_linear_bidirectional_traversal_search_focus_and_stale_removal() {
    use ff_ui::shell::file_list_view::FileListView;
    use ff_ui_core::explorer_types::ExplorerFileItem;
    use windows::Win32::UI::Accessibility::UIA_HasKeyboardFocusPropertyId;

    let _win_guard = acquire_ui_test_window_guard();
    let hwnd_guard = create_positioned_uia_test_hwnd(120, 100, 800, 600);
    let hwnd = hwnd_guard.as_raw();
    let owner_state = Arc::new(UiaOwnerState::new());
    let root_key = UiaNodeKey::root();

    // --- T1: Unified search focus identity & stale removal mid-action ---
    {
        let mut flv = FileListView::new();
        flv.set_search_mode(true, "match", false);
        flv.set_items(
            vec![
                ExplorerFileItem {
                    name: "match_0.txt".to_owned(),
                    full_path: r"C:\Work\match_0.txt".to_owned(),
                    volume_row_id: 1,
                    frn: 100,
                    ..Default::default()
                },
                ExplorerFileItem {
                    name: "match_1.txt".to_owned(),
                    full_path: r"C:\Work\match_1.txt".to_owned(),
                    volume_row_id: 1,
                    frn: 101,
                    ..Default::default()
                },
            ],
            false,
        );
        flv.select_index(0, false);

        let mut nodes = Vec::new();
        let list_key = flv.collect_uia_nodes(root_key, 0, r"C:\Work", &mut nodes);
        let focus_key = flv.uia_focused_key(0, r"C:\Work");
        assert!(focus_key.is_some());

        let snap = Arc::new(UiaTreeSnapshot::new(hwnd, Arc::clone(&owner_state), 1.0));
        let channel = Arc::new(UiaMutationChannel::new(hwnd, K_WM_APP_TEST_UIA_MUTATION));
        let advised = Arc::new(UiaAdvisedEvents::new());
        let root_desc = UiaNodeDescriptor {
            key: root_key,
            control_type: UIA_WindowControlTypeId.0,
            name: "FastFiles".to_owned(),
            children: vec![list_key],
            ..Default::default()
        };
        snap.replace_tree(1.0, root_desc, nodes, focus_key);

        let root_com: IRawElementProviderFragmentRoot = UiaRootProvider::new(
            Arc::clone(&snap) as Arc<dyn UiaProviderModel>,
            Arc::clone(&channel),
            Arc::clone(&advised),
        )
        .into();

        // SAFETY: Exercising live COM UIA provider methods on `root_com`.
        unsafe {
            let focused = root_com
                .GetFocus()
                .expect("T1 search focus must resolve to live search result");
            let focused_simple: IRawElementProviderSimple = focused.cast().expect("simple");
            assert_eq!(
                focused_simple
                    .GetPropertyValue(UIA_NamePropertyId)
                    .expect("name")
                    .to_string(),
                "match_0.txt"
            );
            // Queue an Invoke on match_0.txt BEFORE deleting it.
            let inv: IInvokeProvider = focused.cast().expect("IInvokeProvider");
            inv.Invoke().expect("queue invoke");
            let queued = channel.drain_posted();
            assert_eq!(queued.len(), 1);
            let queued_mut = &queued[0].mutation;
            let (queued_key, queued_gen) = queued[0].source.expect("source element");
            assert_eq!(queued_gen, snap.generation());

            // Delete match_0.txt so match_1.txt shifts into index 0.
            flv.set_items(
                vec![ExplorerFileItem {
                    name: "match_1.txt".to_owned(),
                    full_path: r"C:\Work\match_1.txt".to_owned(),
                    volume_row_id: 1,
                    frn: 101,
                    ..Default::default()
                }],
                false,
            );
            let mut nodes2 = Vec::new();
            let list_key2 = flv.collect_uia_nodes(root_key, 0, r"C:\Work", &mut nodes2);
            let focus_key2 = flv.uia_focused_key(0, r"C:\Work");
            let root_desc2 = UiaNodeDescriptor {
                key: root_key,
                control_type: UIA_WindowControlTypeId.0,
                name: "FastFiles".to_owned(),
                children: vec![list_key2],
                ..Default::default()
            };
            snap.replace_tree(1.0, root_desc2, nodes2, focus_key2);

            // Generation bumped, focus cleared, old provider rejected, and queued mutation fails identity + generation check.
            assert_ne!(queued_gen, snap.generation());
            assert!(!snap.is_same_since(queued_key, queued_gen));
            assert!(snap.focus_key().is_none());
            assert!(root_com.GetFocus().is_err());
            let stale_err = inv
                .Invoke()
                .expect_err("detached search provider must fail safely");
            assert_eq!(stale_err.code(), K_UIA_E_ELEMENTNOTAVAILABLE);
            if let UiaQueuedMutation::List { identity, .. } = queued_mut {
                assert!(
                    flv.index_for_uia_identity(*identity).is_none(),
                    "deleted row identity must not resolve onto replacement row at index 0"
                );
            } else {
                panic!("Expected UiaQueuedMutation::List for search result");
            }
        }
        println!("AFTER T1 search_focus_resolves=true stale_removal_rejected=true");
    }

    // --- T2/T3: Linear bidirectional traversal (including offscreen) + O(1) selection overlay at 1_000..50_000 ---
    let mut prev_steps = 0u64;
    for &n in &[1_000usize, 2_000, 10_000, 50_000] {
        let items: Vec<ExplorerFileItem> = (0..n)
            .map(|i| ExplorerFileItem {
                name: format!("file_{i:05}.txt"),
                full_path: format!(r"C:\Bench\file_{i:05}.txt"),
                volume_row_id: 1,
                frn: (i as u64) + 1,
                ..Default::default()
            })
            .collect();
        let mut list = FileListView::new();
        list.set_items(items, false);
        list.select_index(0, false);

        let t_build = Instant::now();
        let mut nodes = Vec::new();
        let list_key = list.collect_uia_nodes(root_key, 0, r"C:\Bench", &mut nodes);
        let built_descs = nodes.len() + 1;
        let focus_key = list.uia_focused_key(0, r"C:\Bench");
        let root_desc = UiaNodeDescriptor {
            key: root_key,
            control_type: UIA_WindowControlTypeId.0,
            name: "FastFiles".to_owned(),
            children: vec![list_key],
            ..Default::default()
        };
        let snap = Arc::new(UiaTreeSnapshot::new(hwnd, Arc::clone(&owner_state), 1.0));
        snap.replace_tree(1.0, root_desc, nodes, focus_key);
        let build_ms = t_build.elapsed().as_secs_f64() * 1000.0;

        // Selection-only update: ZERO structural rebuilds, ZERO descriptor builds!
        let m_before_sel = snap.metrics();
        let gen_before_sel = snap.generation();
        let t_sel = Instant::now();
        list.select_index(n / 2, false);
        let sel_keys = list.uia_selected_keys(0, r"C:\Bench");
        let new_focus = list.uia_focused_key(0, r"C:\Bench");
        assert!(snap.update_selection_and_focus(list_key, &sel_keys, new_focus));
        let sel_update_ms = t_sel.elapsed().as_secs_f64() * 1000.0;
        let m_after_sel = snap.metrics();
        assert_eq!(snap.generation(), gen_before_sel);
        assert_eq!(m_after_sel.tree_rebuilds, m_before_sel.tree_rebuilds);
        assert_eq!(
            m_after_sel.descriptor_builds,
            m_before_sel.descriptor_builds
        );
        assert_eq!(
            m_after_sel.selection_updates,
            m_before_sel.selection_updates + 1
        );

        let channel = Arc::new(UiaMutationChannel::new(hwnd, K_WM_APP_TEST_UIA_MUTATION));
        let advised = Arc::new(UiaAdvisedEvents::new());
        let root_com: IRawElementProviderFragmentRoot = UiaRootProvider::new(
            Arc::clone(&snap) as Arc<dyn UiaProviderModel>,
            channel,
            advised,
        )
        .into();

        // Full bidirectional traversal across ALL rows including offscreen items!
        snap.reset_metrics();
        let t_walk = Instant::now();
        // SAFETY: Exercising live in-process COM fragment navigation and focus queries.
        let (fwd_steps, bwd_steps, focused_name, focused_has_kb) = unsafe {
            let root_frag: IRawElementProviderFragment = root_com.cast().expect("root frag");
            let list_frag = root_frag
                .Navigate(NavigateDirection_FirstChild)
                .expect("list");
            let mut cur = list_frag
                .Navigate(NavigateDirection_FirstChild)
                .expect("first child");
            let mut fwd = 1usize;
            while let Ok(next) = cur.Navigate(NavigateDirection_NextSibling) {
                cur = next;
                fwd += 1;
            }
            let mut bwd = 1usize;
            while let Ok(prev) = cur.Navigate(NavigateDirection_PreviousSibling) {
                cur = prev;
                bwd += 1;
            }
            let foc = root_com.GetFocus().expect("GetFocus");
            let foc_s: IRawElementProviderSimple = foc.cast().expect("simple");
            let fname = foc_s
                .GetPropertyValue(UIA_NamePropertyId)
                .expect("focus name")
                .to_string();
            let fkb = bool::try_from(
                &foc_s
                    .GetPropertyValue(UIA_HasKeyboardFocusPropertyId)
                    .expect("has kb focus"),
            )
            .expect("bool variant");
            (fwd, bwd, fname, fkb)
        };
        let walk_ms = t_walk.elapsed().as_secs_f64() * 1000.0;
        let walk_m = snap.metrics();
        let expected_children = n + 4; // 4 details headers + n rows
        assert_eq!(fwd_steps, expected_children);
        assert_eq!(bwd_steps, expected_children);
        assert_eq!(walk_m.child_id_copies, 0);
        assert_eq!(walk_m.sibling_comparisons, 0);
        assert_eq!(walk_m.descriptor_clones, 0);
        assert_eq!(focused_name, format!("file_{:05}.txt", n / 2));
        assert!(focused_has_kb);
        if n == 2_000 {
            // Confirm linear scaling as N doubles (1_000 -> 2_000).
            let ratio = walk_m.navigate_steps as f64 / prev_steps.max(1) as f64;
            assert!(
                (ratio - 2.0).abs() < 0.05,
                "Expected linear ~2.0x traversal steps on doubling N, got {ratio:.3}x"
            );
        }
        prev_steps = walk_m.navigate_steps;

        println!(
            "AFTER N={n} build_ms={build_ms:.2} built_descs={built_descs} sel_update_ms={sel_update_ms:.4} sel_rebuilds=0 walk_fwd={fwd_steps} walk_bwd={bwd_steps} walk_ms={walk_ms:.2} child_id_copies={} sibling_comparisons={} descriptor_clones={} navigate_steps={}",
            walk_m.child_id_copies,
            walk_m.sibling_comparisons,
            walk_m.descriptor_clones,
            walk_m.navigate_steps,
        );
    }

    owner_state.retire();
    drop(hwnd_guard);
}

#[test]
fn settings_e1_e2_round_trip_partial_failure_retry_stale_window_and_sorting() {
    use ff_protocol::settings::{
        SettingsPatch, ThemePreference, commit_settings_patch_to_path, default_settings,
        load_settings_from_path, save_settings_to_path,
    };
    use ff_ui::features::settings_dialog::{DestinationSaveStatus, SettingsDraftSession};
    use ff_ui::shell::file_list_view::FileListView;
    use ff_ui_core::commands::{
        CommandRegistry, KeyChord, KeyModifiers, ShortcutMap, noop_handler,
        register_baseline_commands,
    };
    use ff_ui_core::explorer_types::{ExplorerFileItem, ExplorerSortField};

    let dir = tempfile::tempdir().expect("tempdir");
    let s_path = dir.path().join("settings.json");
    let sc_path = dir.path().join("shortcuts.json");
    let blocked_sc_path = dir.path().join("blocked_shortcuts_dir");
    std::fs::create_dir(&blocked_sc_path).expect("create blocked dir");
    let s_str = s_path.to_string_lossy().into_owned();
    let sc_str = sc_path.to_string_lossy().into_owned();
    let blocked_sc_str = blocked_sc_path.to_string_lossy().into_owned();

    let base = default_settings();
    assert!(save_settings_to_path(&base, &s_str));
    let baseline_bytes = std::fs::read(&s_path).expect("read baseline");

    // 1. Page edit + add volume + Cancel -> zero writes, zero indexing reloads.
    let mut cancelled = SettingsDraftSession::load_from_paths(Some(&s_str), Some(&sc_str));
    cancelled.settings_draft.folders_first = false;
    cancelled.settings_draft.natural_sort = false;
    assert!(cancelled.stage_add_volume(r"W:\"));
    cancelled.cancel();
    assert_eq!(std::fs::read(&s_path).expect("unchanged"), baseline_bytes);

    // 2. Window A opens settings, edits preferences + shortcuts; first commit hits partial failure (shortcuts blocked).
    let mut win_a = SettingsDraftSession::load_from_paths(Some(&s_str), Some(&sc_str));
    win_a.settings_draft.folders_first = false;
    win_a.settings_draft.natural_sort = false;
    win_a.settings_draft.default_search_scope = "Current Drive".to_owned();
    win_a.settings_draft.preferred_terminal = "PowerShell".to_owned();
    win_a.settings_draft.preview_enabled = false;
    win_a.settings_draft.storage_categories = vec![("Rust".to_owned(), ".rs;.toml".to_owned())];
    let chord = KeyChord {
        virtual_key: u16::from(b'J'),
        modifiers: KeyModifiers::CONTROL | KeyModifiers::ALT,
    };
    let _ = win_a.shortcut_draft.rebind("file.new-folder", chord, true);

    let mut reload_count = 0usize;
    let mut notify_count = 0usize;
    let rep_partial = win_a.commit_to_paths(
        Some(&s_str),
        Some(&blocked_sc_str),
        false,
        &mut || reload_count += 1,
        &mut || notify_count += 1,
    );
    assert_eq!(rep_partial.settings_status, DestinationSaveStatus::Saved);
    assert_eq!(
        rep_partial.shortcuts_status,
        DestinationSaveStatus::WriteFailed
    );
    assert!(!rep_partial.should_close);
    assert_eq!(reload_count, 0);
    assert_eq!(notify_count, 1);

    // Retry with valid shortcuts path -> succeeds cleanly without rewriting settings.
    let rep_retry = win_a.commit_to_paths(
        Some(&s_str),
        Some(&sc_str),
        false,
        &mut || reload_count += 1,
        &mut || notify_count += 1,
    );
    assert_eq!(rep_retry.settings_status, DestinationSaveStatus::Unchanged);
    assert_eq!(rep_retry.shortcuts_status, DestinationSaveStatus::Saved);
    assert!(rep_retry.should_close);
    assert_eq!(notify_count, 2);

    // 3. Stale Window B (which never saw Window A's commit) commits an unrelated toggle (`theme = Dark`)
    // and then closes (no close-time full save).
    let stale_b_patch = SettingsPatch {
        theme: Some(ThemePreference::Dark),
        ..Default::default()
    };
    let committed_b = commit_settings_patch_to_path(&stale_b_patch, &s_str).expect("B commit");
    assert_eq!(committed_b.theme, ThemePreference::Dark);

    // 4. Simulated restart: reload both settings.json and shortcuts.json from disk!
    let restarted = load_settings_from_path(&s_str, false, None);
    assert_eq!(restarted.theme, ThemePreference::Dark);
    assert!(!restarted.folders_first);
    assert!(!restarted.natural_sort);
    assert_eq!(restarted.default_search_scope, "Current Drive");
    assert_eq!(restarted.preferred_terminal, "PowerShell");
    assert!(!restarted.preview_enabled);
    assert_eq!(
        restarted.storage_categories,
        vec![("Rust".to_owned(), ".rs;.toml".to_owned())]
    );

    let mut reg = CommandRegistry::new();
    let _ = register_baseline_commands(&mut reg, &|_| noop_handler());
    let mut loaded_sc = ShortcutMap::new();
    loaded_sc.reset_defaults(&reg);
    let sc_json = std::fs::read_to_string(&sc_path).expect("read shortcuts.json");
    assert!(loaded_sc.load_json_str(&sc_json, &reg, |_| {}));
    assert_eq!(
        loaded_sc
            .find_by_command("file.new-folder")
            .map(|b| b.chord),
        Some(chord)
    );

    // 5. Apply restarted sort preferences to FileListView and verify mixed + file2/file10 ordering.
    let mut flv = FileListView::new();
    flv.set_sort_options(restarted.folders_first, restarted.natural_sort);
    flv.set_items(
        vec![
            ExplorerFileItem {
                name: "file2.txt".to_owned(),
                full_path: r"C:\T\file2.txt".to_owned(),
                ..Default::default()
            },
            ExplorerFileItem {
                name: "z_dir".to_owned(),
                full_path: r"C:\T\z_dir".to_owned(),
                is_directory: true,
                ..Default::default()
            },
            ExplorerFileItem {
                name: "file10.txt".to_owned(),
                full_path: r"C:\T\file10.txt".to_owned(),
                ..Default::default()
            },
            ExplorerFileItem {
                name: "a_file.txt".to_owned(),
                full_path: r"C:\T\a_file.txt".to_owned(),
                ..Default::default()
            },
        ],
        false,
    );
    flv.sort_in_place(ExplorerSortField::Name, true);
    let names: Vec<&str> = flv.items().iter().map(|i| i.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["a_file.txt", "file10.txt", "file2.txt", "z_dir"]
    );
}

/// Drives a real window through a UI Automation client the way assistive tools do: focus an
/// element, then act on it.
#[test]
fn uia_client_can_focus_then_invoke_shell_elements() {
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationInvokePattern,
        TreeScope_Descendants, UIA_AutomationIdPropertyId, UIA_InvokePatternId,
    };

    use windows::Win32::System::Variant::VARIANT;
    use windows::Win32::UI::WindowsAndMessaging::{DestroyWindow, SW_SHOWNOACTIVATE};

    let _window = acquire_ui_test_window_guard();
    let _ole = OleInitGuard::new();
    let dir = tempfile::tempdir().expect("tempdir");
    let start = dir.path().join("start");
    std::fs::create_dir(&start).expect("start folder");
    let hwnd = WindowShell::create(start.to_str(), SW_SHOWNOACTIVATE.0).expect("window");
    let raw = hwnd.0 as isize;

    let client = std::thread::spawn(move || {
        let hwnd = HWND(raw as *mut core::ffi::c_void);
        let element = |auto: &IUIAutomation, id: &str| -> Option<IUIAutomationElement> {
            // SAFETY: Client calls on this thread's own automation object and a live window.
            unsafe {
                let root = auto.ElementFromHandle(hwnd).ok()?;
                let cond = auto
                    .CreatePropertyCondition(UIA_AutomationIdPropertyId, &VARIANT::from(id))
                    .ok()?;
                root.FindFirst(TreeScope_Descendants, &cond).ok()
            }
        };
        let tab_name = |auto: &IUIAutomation| {
            element(auto, "Chrome.Tab.0")
                // SAFETY: Reads a property of a live element.
                .and_then(|e| unsafe { e.CurrentName() }.ok())
                .map(|n| String::from_utf16_lossy(&n))
                .unwrap_or_default()
        };
        let wait_for_tab = |auto: &IUIAutomation, want: &str| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if tab_name(auto) == want {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            false
        };
        // SAFETY: COM is initialized for this thread before use and released after it.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED)
                .ok()
                .expect("com");
            let result = {
                let auto: IUIAutomation =
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).expect("client");
                let started = wait_for_tab(&auto, "start");

                // Focusing a toolbar button must not press it.
                let up = element(&auto, "Chrome.Up").expect("up button");
                let _ = up.SetFocus();
                std::thread::sleep(Duration::from_millis(300));
                let after_focus = tab_name(&auto);

                // Commands that need a selection are exposed, and disabled without one.
                for id in ["Cut", "Copy", "Rename", "Share", "Delete"] {
                    let button = element(&auto, &format!("Chrome.Cmd.{id}")).expect(id);
                    let enabled = button.CurrentIsEnabled().expect(id);
                    assert!(!enabled.as_bool(), "{id} is enabled with nothing selected");
                }
                for id in ["Sort", "View", "SplitPane", "More"] {
                    let button = element(&auto, &format!("Chrome.Cmd.{id}")).expect(id);
                    let enabled = button.CurrentIsEnabled().expect(id);
                    assert!(enabled.as_bool(), "{id} is disabled");
                }

                // The element that was focused must still accept the action.
                let home = element(&auto, "Sidebar.Item.0").expect("home item");
                let focused = home.SetFocus();
                let invoked = home
                    .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                    .and_then(|p| p.Invoke());
                let navigated = wait_for_tab(&auto, "Home");
                (started, after_focus, focused, invoked, navigated)
            };
            CoUninitialize();
            result
        }
    });

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut msg = MSG::default();
    while !client.is_finished() && Instant::now() < deadline {
        // SAFETY: Pumps this thread's messages so the window can answer the client.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(client.is_finished(), "automation client is stuck");
    let (started, after_focus, focused, invoked, navigated) = client.join().expect("client");
    // SAFETY: Destroys the window this test created.
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    assert!(started, "window did not open the start folder");
    assert_eq!(after_focus, "start", "focusing the Up button pressed it");
    assert!(focused.is_ok(), "{focused:?}");
    assert!(invoked.is_ok(), "{invoked:?}");
    assert!(navigated, "invoking Home did not open it");
}
