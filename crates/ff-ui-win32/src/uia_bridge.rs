//! Live COM UI Automation (UIA) providers (`#[implement]`), FNV-1a runtime ID
//! verification, `ClientToScreen` physical-pixel bounds, `WM_GETOBJECT` bridge,
//! `PostMessageW` mutation marshaling, and post-lock event notifications.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ff_ui_core::ui_theme::RectF;
use ff_ui_core::uia::{
    UiaBrowseActionKind, UiaBrowseActionRequest, UiaEventKind, UiaEventNotification,
    UiaEventRouter, UiaHomeActionKind, UiaHomeActionRequest, UiaOwnerState, UiaOwnerStatePtr,
    UiaSurface, uia_hash_high, uia_hash_low, uia_hash_str, uia_item_identity_hash,
};
use parking_lot::{Mutex, RwLock};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::System::Com::SAFEARRAY;
use windows::Win32::System::Ole::{SafeArrayCreateVector, SafeArrayDestroy, SafeArrayPutElement};
use windows::Win32::System::Variant::{VARIANT, VT_I4, VT_UNKNOWN};
use windows::Win32::UI::Accessibility::{
    ExpandCollapseState, ExpandCollapseState_Collapsed, ExpandCollapseState_Expanded,
    ExpandCollapseState_LeafNode, IExpandCollapseProvider, IExpandCollapseProvider_Impl,
    IInvokeProvider, IInvokeProvider_Impl, IRawElementProviderAdviseEvents,
    IRawElementProviderAdviseEvents_Impl, IRawElementProviderFragment,
    IRawElementProviderFragment_Impl, IRawElementProviderFragmentRoot,
    IRawElementProviderFragmentRoot_Impl, IRawElementProviderSimple,
    IRawElementProviderSimple_Impl, IScrollItemProvider, IScrollItemProvider_Impl,
    ISelectionItemProvider, ISelectionItemProvider_Impl, ISelectionProvider,
    ISelectionProvider_Impl, NavigateDirection, NavigateDirection_FirstChild,
    NavigateDirection_LastChild, NavigateDirection_NextSibling, NavigateDirection_Parent,
    NavigateDirection_PreviousSibling, ProviderOptions, ProviderOptions_ServerSideProvider,
    ProviderOptions_UseComThreading, StructureChangeType_ChildrenBulkAdded,
    StructureChangeType_ChildrenBulkRemoved, StructureChangeType_ChildrenInvalidated,
    UIA_AutomationFocusChangedEventId, UIA_AutomationIdPropertyId, UIA_ButtonControlTypeId,
    UIA_ClassNamePropertyId, UIA_ControlTypePropertyId, UIA_EVENT_ID, UIA_ExpandCollapsePatternId,
    UIA_HasKeyboardFocusPropertyId, UIA_HelpTextPropertyId, UIA_Invoke_InvokedEventId,
    UIA_InvokePatternId, UIA_IsContentElementPropertyId, UIA_IsControlElementPropertyId,
    UIA_IsEnabledPropertyId, UIA_IsExpandCollapsePatternAvailablePropertyId,
    UIA_IsInvokePatternAvailablePropertyId, UIA_IsKeyboardFocusablePropertyId,
    UIA_IsOffscreenPropertyId, UIA_IsScrollItemPatternAvailablePropertyId,
    UIA_IsSelectionItemPatternAvailablePropertyId, UIA_IsSelectionPatternAvailablePropertyId,
    UIA_ItemStatusPropertyId, UIA_ItemTypePropertyId, UIA_ListControlTypeId,
    UIA_ListItemControlTypeId, UIA_NamePropertyId, UIA_PATTERN_ID, UIA_PROPERTY_ID,
    UIA_PaneControlTypeId, UIA_ScrollItemPatternId, UIA_Selection_InvalidatedEventId,
    UIA_SelectionItem_ElementAddedToSelectionEventId,
    UIA_SelectionItem_ElementRemovedFromSelectionEventId, UIA_SelectionItemIsSelectedPropertyId,
    UIA_SelectionItemPatternId, UIA_SelectionPatternId, UIA_WindowControlTypeId,
    UiaAppendRuntimeId, UiaClientsAreListening, UiaDisconnectProvider, UiaHostProviderFromHwnd,
    UiaRaiseAutomationEvent, UiaRaiseAutomationPropertyChangedEvent, UiaRaiseStructureChangedEvent,
    UiaRect, UiaReturnRawElementProvider, UiaRootObjectId,
};
use windows::Win32::UI::WindowsAndMessaging::{IsWindow, PostMessageW, WM_GETOBJECT};
use windows_core::{
    BOOL, ComObjectInterface, Error, HRESULT, IUnknown, Interface, Result, implement,
};

/// Standard UI Automation error returned when a fragment or its owner window is stale.
pub const K_UIA_E_ELEMENTNOTAVAILABLE: HRESULT = HRESULT(0x8004_0201u32 as i32);

fn err_not_available<T>() -> Result<T> {
    Err(Error::from_hresult(K_UIA_E_ELEMENTNOTAVAILABLE))
}

fn err_ok_null<T>() -> Result<T> {
    Err(Error::empty())
}

/// Surface namespace tag embedded in UIA runtime IDs so elements across distinct
/// shell regions never collide.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum UiaSurfaceNamespace {
    #[default]
    Root = 0,
    Chrome = 1,
    Sidebar = 2,
    Browse = 3,
    Home = 4,
    Inspector = 5,
    Treemap = 6,
}

/// Stable FNV-1a identity key for any UIA element or container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct UiaNodeKey {
    pub namespace: UiaSurfaceNamespace,
    pub scope_hash: u64,
    pub item_hash: u64,
}

impl UiaNodeKey {
    #[must_use]
    pub const fn root() -> Self {
        Self {
            namespace: UiaSurfaceNamespace::Root,
            scope_hash: 1,
            item_hash: 0,
        }
    }

    #[must_use]
    pub const fn new(namespace: UiaSurfaceNamespace, scope_hash: u64, item_hash: u64) -> Self {
        Self {
            namespace,
            scope_hash,
            item_hash,
        }
    }

    /// Encodes the 6-element runtime ID slice prefixed with `UiaAppendRuntimeId`.
    #[must_use]
    pub const fn runtime_id_parts(self) -> [i32; 6] {
        [
            UiaAppendRuntimeId as i32,
            self.namespace as i32,
            uia_hash_low(self.scope_hash),
            uia_hash_high(self.scope_hash),
            uia_hash_low(self.item_hash),
            uia_hash_high(self.item_hash),
        ]
    }
}

/// Allocates a `VT_I4` `SAFEARRAY` containing `[UiaAppendRuntimeId, namespace, scope_lo, scope_hi, item_lo, item_hi]`.
fn make_runtime_id_safearray(key: UiaNodeKey) -> Result<*mut SAFEARRAY> {
    let parts = key.runtime_id_parts();
    // SAFETY: `SafeArrayCreateVector` allocates a 1D `VT_I4` array of 6 elements.
    let psa = unsafe { SafeArrayCreateVector(VT_I4, 0, parts.len() as u32) };
    if psa.is_null() {
        return Err(Error::from_hresult(HRESULT(0x8007_000Eu32 as i32))); // E_OUTOFMEMORY
    }
    for (i, val) in parts.iter().enumerate() {
        let idx = i as i32;
        let put_res = unsafe {
            // SAFETY: `psa` is a valid 6-element `VT_I4` SAFEARRAY; `idx` is in `0..6`.
            SafeArrayPutElement(psa, &raw const idx, (val as *const i32).cast())
        };
        if let Err(err) = put_res {
            // SAFETY: Free partially populated SAFEARRAY on failure.
            unsafe {
                let _ = SafeArrayDestroy(psa);
            }
            return Err(err);
        }
    }
    Ok(psa)
}

/// Allocates a `VT_UNKNOWN` `SAFEARRAY` of `IRawElementProviderSimple` pointers.
fn make_unknown_safearray(items: &[IRawElementProviderSimple]) -> Result<*mut SAFEARRAY> {
    let count = u32::try_from(items.len()).unwrap_or(u32::MAX);
    // SAFETY: `SafeArrayCreateVector` allocates a 1D `VT_UNKNOWN` SAFEARRAY of `count` items.
    let psa = unsafe { SafeArrayCreateVector(VT_UNKNOWN, 0, count) };
    if psa.is_null() {
        return Err(Error::from_hresult(HRESULT(0x8007_000Eu32 as i32)));
    }
    for (i, item) in items.iter().enumerate() {
        let idx = i as i32;
        // SAFETY: `SafeArrayPutElement` for `VT_UNKNOWN` expects the `IUnknown*` raw interface pointer and calls `AddRef`.
        if let Err(err) = unsafe { SafeArrayPutElement(psa, &raw const idx, item.as_raw()) } {
            // SAFETY: Free partially populated SAFEARRAY on failure.
            unsafe {
                let _ = SafeArrayDestroy(psa);
            }
            return Err(err);
        }
    }
    Ok(psa)
}

/// Converts a client-space DIP rectangle into physical screen coordinates using `ClientToScreen` + `dpi_scale`.
#[must_use]
pub fn client_dip_to_screen_uia_rect(hwnd: HWND, bounds_dip: RectF, dpi_scale: f32) -> UiaRect {
    let scale = if dpi_scale > 0.0 {
        f64::from(dpi_scale)
    } else {
        1.0
    };
    let mut origin = POINT { x: 0, y: 0 };
    if !hwnd.0.is_null() {
        // SAFETY: Validating `hwnd` and translating client `(0, 0)` to screen coordinates.
        unsafe {
            if IsWindow(Some(hwnd)).as_bool() {
                let _ = ClientToScreen(hwnd, &mut origin);
            }
        }
    }
    let width_dip = f64::from(bounds_dip.width().max(0.0));
    let height_dip = f64::from(bounds_dip.height().max(0.0));
    UiaRect {
        left: f64::from(origin.x) + f64::from(bounds_dip.left) * scale,
        top: f64::from(origin.y) + f64::from(bounds_dip.top) * scale,
        width: width_dip * scale,
        height: height_dip * scale,
    }
}

/// Action kind queued when a COM UIA caller invokes a pattern method on a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiaNodeMutationKind {
    Select,
    AddToSelection,
    RemoveFromSelection,
    Invoke,
    ScrollIntoView,
    SetFocus,
    Expand,
    Collapse,
}

/// Typed UIA mutation marshaled from an MTA/RPC COM thread to the UI thread via `PostMessageW`.
#[derive(Debug, Clone)]
pub enum UiaQueuedMutation {
    Browse(UiaBrowseActionRequest),
    Home(UiaHomeActionRequest),
    List {
        pane: i32,
        scope_hash: u64,
        index: usize,
        identity: u64,
        action: u32,
    },
    ListHeader {
        index: usize,
        identity: u64,
    },
    Node {
        key: UiaNodeKey,
        kind: UiaNodeMutationKind,
    },
}

/// Thread-safe `PostMessageW` mutation channel from UIA COM providers to the UI thread.
pub struct UiaMutationChannel {
    hwnd: isize,
    wm_app_msg: u32,
    queue: Mutex<VecDeque<UiaPostedMutation>>,
}

/// A queued mutation with the provider it came from, so the UI thread can tell whether
/// that element still stands for the same item.
#[derive(Debug, Clone)]
pub struct UiaPostedMutation {
    /// Element and snapshot generation the caller acted on, if it came from a provider.
    pub source: Option<(UiaNodeKey, u64)>,
    pub mutation: UiaQueuedMutation,
}

impl UiaMutationChannel {
    #[must_use]
    pub fn new(hwnd: HWND, wm_app_msg: u32) -> Self {
        Self {
            hwnd: hwnd.0 as isize,
            wm_app_msg,
            queue: Mutex::new(VecDeque::new()),
        }
    }

    pub fn set_hwnd(&self, _hwnd: HWND) {
        // Prefer creating a new channel per window lifetime; kept for immutable handle checks.
    }

    #[must_use]
    pub fn hwnd(&self) -> HWND {
        HWND(self.hwnd as *mut c_void)
    }

    /// Enqueues `mutation` tagged with the element it came from and wakes the UI thread
    /// via `PostMessageW`.
    pub fn post_from(
        &self,
        source: Option<(UiaNodeKey, u64)>,
        mutation: UiaQueuedMutation,
    ) -> bool {
        let hwnd = self.hwnd();
        if hwnd.0.is_null() {
            return false;
        }
        // SAFETY: Checking `IsWindow` before queueing and posting.
        if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
            return false;
        }
        {
            let mut q = self.queue.lock();
            q.push_back(UiaPostedMutation { source, mutation });
        }
        // SAFETY: `PostMessageW` wakes the UI window procedure with no raw pointer in `LPARAM`.
        unsafe { PostMessageW(Some(hwnd), self.wm_app_msg, WPARAM(0), LPARAM(0)).is_ok() }
    }

    /// Enqueues `mutation` and wakes the UI thread via `PostMessageW`.
    pub fn post(&self, mutation: UiaQueuedMutation) -> bool {
        self.post_from(None, mutation)
    }

    /// Drains all queued mutations on the UI thread (discarding their sources).
    pub fn drain(&self) -> Vec<UiaQueuedMutation> {
        let mut q = self.queue.lock();
        q.drain(..).map(|p| p.mutation).collect()
    }

    /// Drains all queued mutations along with the element each one came from.
    pub fn drain_posted(&self) -> Vec<UiaPostedMutation> {
        let mut q = self.queue.lock();
        q.drain(..).collect()
    }

    pub fn clear(&self) {
        self.queue.lock().clear();
    }
}

/// Optional semantic link from a UIA node back to a `UiaSurface` browse/home/search action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiaActionBinding {
    NodeOnly,
    Browse {
        pane: i32,
        column: i32,
        row: i32,
        path_hash: u64,
        item_hash: u64,
    },
    HomeItem {
        pane: i32,
        global_index: i32,
        section_kind: i32,
        index_in_section: i32,
        value_hash: u64,
    },
    HomeClear {
        pane: i32,
        section_kind: i32,
        clear_kind: i32,
    },
    SearchItem {
        pane: i32,
        scope_hash: u64,
        index: usize,
        identity: u64,
    },
    ListHeader {
        index: usize,
        identity: u64,
    },
}

/// Complete descriptor of a live UIA element or container node.
#[derive(Debug, Clone)]
pub struct UiaNodeDescriptor {
    pub key: UiaNodeKey,
    pub control_type: i32,
    pub name: String,
    pub automation_id: String,
    pub help_text: String,
    pub class_name: String,
    pub item_type: String,
    pub item_status: String,
    pub bounds_dip: RectF,
    pub is_offscreen: bool,
    pub is_enabled: bool,
    pub is_keyboard_focusable: bool,
    pub has_keyboard_focus: bool,
    pub is_control_element: bool,
    pub is_content_element: bool,
    pub supports_selection: bool,
    pub can_select_multiple: bool,
    pub is_selection_required: bool,
    pub supports_selection_item: bool,
    pub is_selected: bool,
    pub supports_invoke: bool,
    pub supports_scroll_item: bool,
    pub supports_expand_collapse: bool,
    pub expand_collapse_state: ExpandCollapseState,
    pub parent: Option<UiaNodeKey>,
    pub children: Vec<UiaNodeKey>,
    pub action_binding: UiaActionBinding,
}

impl Default for UiaNodeDescriptor {
    fn default() -> Self {
        Self {
            key: UiaNodeKey::default(),
            control_type: UIA_PaneControlTypeId.0,
            name: String::new(),
            automation_id: String::new(),
            help_text: String::new(),
            class_name: String::new(),
            item_type: String::new(),
            item_status: String::new(),
            bounds_dip: RectF::default(),
            is_offscreen: false,
            is_enabled: true,
            is_keyboard_focusable: false,
            has_keyboard_focus: false,
            is_control_element: true,
            is_content_element: true,
            supports_selection: false,
            can_select_multiple: false,
            is_selection_required: false,
            supports_selection_item: false,
            is_selected: false,
            supports_invoke: false,
            supports_scroll_item: false,
            supports_expand_collapse: false,
            expand_collapse_state: ExpandCollapseState_LeafNode,
            parent: None,
            children: Vec::new(),
            action_binding: UiaActionBinding::NodeOnly,
        }
    }
}

impl UiaNodeDescriptor {
    /// Whether `other` stands for the same item offering the same actions, so a provider
    /// made for one may act on the other. Position, bounds and selection may differ.
    fn is_same_element(&self, other: &Self) -> bool {
        self.key == other.key
            && self.control_type == other.control_type
            && self.name == other.name
            && self.help_text == other.help_text
            && self.supports_invoke == other.supports_invoke
            && self.supports_selection_item == other.supports_selection_item
            && self.supports_expand_collapse == other.supports_expand_collapse
            && match (&self.action_binding, &other.action_binding) {
                (
                    UiaActionBinding::Browse {
                        pane: a,
                        path_hash: b,
                        item_hash: c,
                        ..
                    },
                    UiaActionBinding::Browse {
                        pane: x,
                        path_hash: y,
                        item_hash: z,
                        ..
                    },
                ) => (a, b, c) == (x, y, z),
                (
                    UiaActionBinding::SearchItem {
                        pane: a,
                        scope_hash: b,
                        identity: c,
                        ..
                    },
                    UiaActionBinding::SearchItem {
                        pane: x,
                        scope_hash: y,
                        identity: z,
                        ..
                    },
                ) => (a, b, c) == (x, y, z),
                (a, b) => a == b,
            }
    }
}

/// Shared immutable node reference paired with live dynamic selection/focus state.
#[derive(Debug, Clone)]
pub struct UiaResolvedNode {
    pub desc: Arc<UiaNodeDescriptor>,
    pub is_selected: bool,
    pub has_keyboard_focus: bool,
}

/// Lightweight telemetry counters for UIA snapshot publication and traversal costs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UiaSnapshotMetrics {
    pub tree_rebuilds: u64,
    pub descriptor_builds: u64,
    pub selection_updates: u64,
    pub descriptor_clones: u64,
    pub child_id_copies: u64,
    pub sibling_comparisons: u64,
    pub navigate_steps: u64,
}

#[derive(Default)]
struct AtomicUiaMetrics {
    tree_rebuilds: AtomicU64,
    descriptor_builds: AtomicU64,
    selection_updates: AtomicU64,
    descriptor_clones: AtomicU64,
    child_id_copies: AtomicU64,
    sibling_comparisons: AtomicU64,
    navigate_steps: AtomicU64,
}

impl AtomicUiaMetrics {
    fn snapshot(&self) -> UiaSnapshotMetrics {
        UiaSnapshotMetrics {
            tree_rebuilds: self.tree_rebuilds.load(Ordering::Relaxed),
            descriptor_builds: self.descriptor_builds.load(Ordering::Relaxed),
            selection_updates: self.selection_updates.load(Ordering::Relaxed),
            descriptor_clones: self.descriptor_clones.load(Ordering::Relaxed),
            child_id_copies: self.child_id_copies.load(Ordering::Relaxed),
            sibling_comparisons: self.sibling_comparisons.load(Ordering::Relaxed),
            navigate_steps: self.navigate_steps.load(Ordering::Relaxed),
        }
    }

    fn reset(&self) {
        self.tree_rebuilds.store(0, Ordering::Relaxed);
        self.descriptor_builds.store(0, Ordering::Relaxed);
        self.selection_updates.store(0, Ordering::Relaxed);
        self.descriptor_clones.store(0, Ordering::Relaxed);
        self.child_id_copies.store(0, Ordering::Relaxed);
        self.sibling_comparisons.store(0, Ordering::Relaxed);
        self.navigate_steps.store(0, Ordering::Relaxed);
    }
}

/// Outcome of an indexed neighbor navigation query against a [`UiaProviderModel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiaNavigateOutcome {
    /// The source node is missing or no longer stands for the item it was made for.
    Stale,
    /// The source node is live, with an optional neighbor in the requested direction
    /// and the current snapshot structural generation.
    Live {
        target: Option<UiaNodeKey>,
        generation: u64,
    },
}

/// Thread-safe backend queried by COM UIA provider objects.
pub trait UiaProviderModel: Send + Sync {
    fn hwnd(&self) -> HWND;
    fn dpi_scale(&self) -> f32;
    fn owner_state(&self) -> &UiaOwnerStatePtr;
    fn generation(&self) -> u64;
    /// Whether the element published as `key` in `generation` still stands for the same
    /// item. Rebuilding the tree alone does not detach a provider: assistive tools focus an
    /// element, which rebuilds the tree, and then act on it.
    fn is_same_since(&self, key: UiaNodeKey, generation: u64) -> bool;
    fn root_key(&self) -> UiaNodeKey;
    fn focus_key(&self) -> Option<UiaNodeKey>;
    fn resolve_node(&self, key: UiaNodeKey) -> Option<Arc<UiaNodeDescriptor>>;
    fn resolve_node_state(&self, key: UiaNodeKey) -> Option<UiaResolvedNode>;
    fn navigate_neighbor(
        &self,
        key: UiaNodeKey,
        expected_generation: Option<u64>,
        direction: NavigateDirection,
    ) -> UiaNavigateOutcome;
    fn node_from_client_dip(&self, x_dip: f32, y_dip: f32) -> Option<UiaNodeKey>;
    fn selected_children(&self, container_key: UiaNodeKey) -> Vec<UiaNodeKey>;
    fn selection_container(&self, item_key: UiaNodeKey) -> Option<UiaNodeKey>;
}

#[derive(Debug)]
struct IndexedNode {
    desc: Arc<UiaNodeDescriptor>,
    /// Generation since which this key has stood for the same item without a gap.
    since: u64,
    prev_sibling: Option<UiaNodeKey>,
    next_sibling: Option<UiaNodeKey>,
    first_child: Option<UiaNodeKey>,
    last_child: Option<UiaNodeKey>,
}

#[derive(Debug, Default)]
struct UiaTreeData {
    generation: u64,
    dpi_scale: f32,
    root_key: UiaNodeKey,
    focus_key: Option<UiaNodeKey>,
    root_has_keyboard_focus: bool,
    nodes: HashMap<UiaNodeKey, IndexedNode>,
    order: Vec<UiaNodeKey>,
    selected_keys: HashSet<UiaNodeKey>,
    selected_by_container: HashMap<UiaNodeKey, Vec<UiaNodeKey>>,
}

/// Concrete `RwLock`-backed UIA snapshot model updated by the UI thread and read
/// concurrently by UIAutomationCore worker threads without blocking the message loop.
pub struct UiaTreeSnapshot {
    hwnd: isize,
    owner_state: UiaOwnerStatePtr,
    data: RwLock<UiaTreeData>,
    metrics: AtomicUiaMetrics,
}

impl UiaTreeSnapshot {
    #[must_use]
    pub fn new(hwnd: HWND, owner_state: UiaOwnerStatePtr, dpi_scale: f32) -> Self {
        let root_key = UiaNodeKey::root();
        let mut nodes = HashMap::new();
        nodes.insert(
            root_key,
            IndexedNode {
                desc: Arc::new(UiaNodeDescriptor {
                    key: root_key,
                    control_type: UIA_WindowControlTypeId.0,
                    name: "FastFiles".to_owned(),
                    automation_id: "FastFiles.Root".to_owned(),
                    is_keyboard_focusable: true,
                    ..Default::default()
                }),
                since: 1,
                prev_sibling: None,
                next_sibling: None,
                first_child: None,
                last_child: None,
            },
        );
        Self {
            hwnd: hwnd.0 as isize,
            owner_state,
            data: RwLock::new(UiaTreeData {
                generation: 1,
                dpi_scale: if dpi_scale > 0.0 { dpi_scale } else { 1.0 },
                root_key,
                focus_key: None,
                root_has_keyboard_focus: false,
                nodes,
                order: vec![root_key],
                selected_keys: HashSet::new(),
                selected_by_container: HashMap::new(),
            }),
            metrics: AtomicUiaMetrics::default(),
        }
    }

    #[must_use]
    pub fn metrics(&self) -> UiaSnapshotMetrics {
        self.metrics.snapshot()
    }

    pub fn reset_metrics(&self) {
        self.metrics.reset();
    }

    /// Replaces the entire UIA tree snapshot atomically, pre-indexing direct
    /// parent/child/sibling links in O(N) so all subsequent navigation is O(1)
    /// with zero child-list copies and zero descriptor clones.
    pub fn replace_tree(
        &self,
        dpi_scale: f32,
        root_desc: UiaNodeDescriptor,
        extra_nodes: Vec<UiaNodeDescriptor>,
        focus_key: Option<UiaNodeKey>,
    ) {
        let root_key = root_desc.key;
        let root_has_keyboard_focus = root_desc.has_keyboard_focus;
        let total = 1 + extra_nodes.len();
        let mut nodes: HashMap<UiaNodeKey, IndexedNode> = HashMap::with_capacity(total);
        let mut order: Vec<UiaNodeKey> = Vec::with_capacity(total);
        let mut selected_keys: HashSet<UiaNodeKey> = HashSet::new();

        order.push(root_key);
        if root_desc.is_selected {
            selected_keys.insert(root_key);
        }
        nodes.insert(
            root_key,
            IndexedNode {
                desc: Arc::new(root_desc),
                since: 0,
                prev_sibling: None,
                next_sibling: None,
                first_child: None,
                last_child: None,
            },
        );

        for node in extra_nodes {
            let key = node.key;
            if node.is_selected {
                selected_keys.insert(key);
            }
            order.push(key);
            nodes.insert(
                key,
                IndexedNode {
                    desc: Arc::new(node),
                    since: 0,
                    prev_sibling: None,
                    next_sibling: None,
                    first_child: None,
                    last_child: None,
                },
            );
        }

        // O(N) neighbor indexing pass over every parent's published child list.
        let mut selected_by_container: HashMap<UiaNodeKey, Vec<UiaNodeKey>> = HashMap::new();
        for &parent_key in &order {
            let Some(parent_desc) = nodes.get(&parent_key).map(|n| Arc::clone(&n.desc)) else {
                continue;
            };
            if parent_desc.children.is_empty() {
                continue;
            }
            let mut first_valid: Option<UiaNodeKey> = None;
            let mut prev_valid: Option<UiaNodeKey> = None;
            let parent_supports_sel = parent_desc.supports_selection;

            for &child_key in &parent_desc.children {
                if !nodes.contains_key(&child_key) || prev_valid == Some(child_key) {
                    continue;
                }
                if first_valid.is_none() {
                    first_valid = Some(child_key);
                }
                if let Some(prev_key) = prev_valid
                    && let Some(prev_entry) = nodes.get_mut(&prev_key)
                {
                    prev_entry.next_sibling = Some(child_key);
                }
                if let Some(child_entry) = nodes.get_mut(&child_key) {
                    child_entry.prev_sibling = prev_valid;
                }
                if parent_supports_sel && selected_keys.contains(&child_key) {
                    selected_by_container
                        .entry(parent_key)
                        .or_default()
                        .push(child_key);
                }
                prev_valid = Some(child_key);
            }
            if let Some(parent_entry) = nodes.get_mut(&parent_key) {
                parent_entry.first_child = first_valid;
                parent_entry.last_child = prev_valid;
            }
        }

        // Explicitly clear focus if the target does not exist in the published tree.
        let validated_focus = focus_key.filter(|k| nodes.contains_key(k));

        let mut guard = self.data.write();
        let generation = guard.generation.wrapping_add(1).max(1);
        for (key, node) in &mut nodes {
            node.since = match guard.nodes.get(key) {
                Some(prev) if prev.desc.is_same_element(&node.desc) => prev.since,
                _ => generation,
            };
        }
        guard.generation = generation;
        guard.dpi_scale = if dpi_scale > 0.0 { dpi_scale } else { 1.0 };
        guard.root_key = root_key;
        guard.focus_key = validated_focus;
        guard.root_has_keyboard_focus = root_has_keyboard_focus;
        guard.nodes = nodes;
        guard.order = order;
        guard.selected_keys = selected_keys;
        guard.selected_by_container = selected_by_container;

        self.metrics.tree_rebuilds.fetch_add(1, Ordering::Relaxed);
        self.metrics
            .descriptor_builds
            .fetch_add(total as u64, Ordering::Relaxed);
    }

    /// Updates selection and focus state for `container_key` in place without
    /// rebuilding unchanged descriptors, child lists, or bumping structural generation.
    /// Returns `false` if `container_key` is absent and a structural rebuild is required.
    pub fn update_selection_and_focus(
        &self,
        container_key: UiaNodeKey,
        selected_keys: &[UiaNodeKey],
        focus_key: Option<UiaNodeKey>,
    ) -> bool {
        let mut guard = self.data.write();
        if !guard.nodes.contains_key(&container_key) {
            return false;
        }
        guard.focus_key = focus_key.filter(|k| guard.nodes.contains_key(k));

        if let Some(prev) = guard.selected_by_container.remove(&container_key) {
            for k in prev {
                guard.selected_keys.remove(&k);
            }
        }
        let mut next_selected = Vec::with_capacity(selected_keys.len());
        for &k in selected_keys {
            if guard.nodes.contains_key(&k) && guard.selected_keys.insert(k) {
                next_selected.push(k);
            }
        }
        if !next_selected.is_empty() {
            guard
                .selected_by_container
                .insert(container_key, next_selected);
        }
        self.metrics
            .selection_updates
            .fetch_add(1, Ordering::Relaxed);
        true
    }

    /// Updates focus in place without rebuilding the tree or bumping structural generation.
    pub fn update_focus_only(&self, focus_key: Option<UiaNodeKey>) {
        let mut guard = self.data.write();
        guard.focus_key = focus_key.filter(|k| guard.nodes.contains_key(k));
        self.metrics
            .selection_updates
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Projects a `ff_ui_core::uia::UiaSurface` (Browse columns, Home items, and
    /// Search results) into a live [`UiaTreeSnapshot`].
    pub fn sync_from_uia_surface(&self, surface: &dyn UiaSurface, window_bounds_dip: RectF) {
        let geom = surface.uia_geometry();
        let dpi_scale = if geom.dpi_scale > 0.0 {
            geom.dpi_scale
        } else {
            1.0
        };
        let root_key = UiaNodeKey::root();
        let mut root_children = Vec::new();
        let mut nodes = Vec::new();
        let mut focus_key = None;

        if surface.uia_browse_content_active() {
            let pane_count = surface.uia_pane_count();
            for pane in 0..pane_count {
                let is_home = surface.uia_pane_is_home(pane);
                if is_home {
                    let scope = uia_hash_str(&format!("home:pane:{pane}"));
                    let container_key = UiaNodeKey::new(UiaSurfaceNamespace::Home, scope, 0);
                    let mut child_keys = Vec::new();
                    let item_count = surface.uia_home_item_count(pane);
                    let focused_idx = surface.uia_home_focus_index(pane);
                    for idx in 0..item_count {
                        let item = surface.uia_home_item_info_of(pane, idx);
                        let item_hash = uia_hash_str(&format!(
                            "{}:{}:{}",
                            item.section_kind, item.index_in_section, item.value
                        ));
                        let key = UiaNodeKey::new(UiaSurfaceNamespace::Home, scope, item_hash);
                        let has_focus = focused_idx == Some(idx) && geom.keyboard_focus;
                        if has_focus {
                            focus_key = Some(key);
                        }
                        child_keys.push(key);
                        nodes.push(UiaNodeDescriptor {
                            key,
                            control_type: UIA_ListItemControlTypeId.0,
                            name: item.primary.clone(),
                            automation_id: format!("Home.Item.{}.{}", item.section_kind, idx),
                            help_text: item.secondary.clone(),
                            bounds_dip: RectF::new(
                                item.x,
                                item.y,
                                item.x + item.width,
                                item.y + item.height,
                            ),
                            is_enabled: item.enabled,
                            is_keyboard_focusable: true,
                            has_keyboard_focus: has_focus,
                            supports_invoke: true,
                            supports_scroll_item: true,
                            parent: Some(container_key),
                            action_binding: UiaActionBinding::HomeItem {
                                pane: pane as i32,
                                global_index: item.global_index,
                                section_kind: item.section_kind,
                                index_in_section: item.index_in_section,
                                value_hash: uia_hash_str(&item.value),
                            },
                            ..Default::default()
                        });
                    }
                    root_children.push(container_key);
                    nodes.push(UiaNodeDescriptor {
                        key: container_key,
                        control_type: UIA_ListControlTypeId.0,
                        name: "Home".to_owned(),
                        automation_id: format!("Home.Pane.{pane}"),
                        bounds_dip: RectF::new(
                            geom.origin_x_dip,
                            geom.origin_y_dip,
                            geom.origin_x_dip + geom.width_dip,
                            geom.origin_y_dip + geom.height_dip,
                        ),
                        parent: Some(root_key),
                        children: child_keys,
                        ..Default::default()
                    });
                } else {
                    let col_count = surface.uia_column_count(pane);
                    let focused_col = surface.uia_focused_column(pane);
                    for col in 0..col_count {
                        let col_info = surface.uia_column_info_of(pane, col);
                        let path_hash = uia_hash_str(&col_info.path);
                        let col_key = UiaNodeKey::new(UiaSurfaceNamespace::Browse, path_hash, 0);
                        let focused_row = surface.uia_focused_row(pane, col);
                        let mut row_keys = Vec::with_capacity(col_info.item_count);
                        for row in 0..col_info.item_count {
                            let item = surface.uia_item_info_of(pane, col, row);
                            let item_hash = uia_item_identity_hash(
                                item.volume_row_id,
                                item.file_id_low,
                                item.file_id_high,
                                &item.full_path,
                            );
                            let item_key =
                                UiaNodeKey::new(UiaSurfaceNamespace::Browse, path_hash, item_hash);
                            let has_focus = (col == focused_col && focused_row == Some(row))
                                && geom.keyboard_focus;
                            if has_focus {
                                focus_key = Some(item_key);
                            }
                            row_keys.push(item_key);
                            nodes.push(UiaNodeDescriptor {
                                key: item_key,
                                control_type: UIA_ListItemControlTypeId.0,
                                name: item.name.clone(),
                                automation_id: format!("Browse.Item.{pane}.{col}.{row}"),
                                item_type: if item.is_directory {
                                    "Folder".to_owned()
                                } else {
                                    "File".to_owned()
                                },
                                is_keyboard_focusable: true,
                                has_keyboard_focus: has_focus,
                                supports_selection_item: true,
                                is_selected: item.selected,
                                supports_invoke: true,
                                supports_scroll_item: true,
                                supports_expand_collapse: item.is_directory,
                                expand_collapse_state: if item.is_directory {
                                    ExpandCollapseState_Collapsed
                                } else {
                                    ExpandCollapseState_LeafNode
                                },
                                parent: Some(col_key),
                                action_binding: UiaActionBinding::Browse {
                                    pane: pane as i32,
                                    column: col as i32,
                                    row: row as i32,
                                    path_hash,
                                    item_hash,
                                },
                                ..Default::default()
                            });
                        }
                        root_children.push(col_key);
                        nodes.push(UiaNodeDescriptor {
                            key: col_key,
                            control_type: UIA_ListControlTypeId.0,
                            name: if col_info.display_path.is_empty() {
                                col_info.path.clone()
                            } else {
                                col_info.display_path.clone()
                            },
                            automation_id: format!("Browse.Column.{pane}.{col}"),
                            item_status: col_info.status_text.clone(),
                            supports_selection: true,
                            can_select_multiple: true,
                            is_selection_required: false,
                            parent: Some(root_key),
                            children: row_keys,
                            ..Default::default()
                        });
                    }
                }
            }
        }

        if surface.uia_search_visible() {
            let scope = uia_hash_str("search:results");
            let list_key = UiaNodeKey::new(UiaSurfaceNamespace::Browse, scope, 0);
            let count = surface.uia_search_result_count();
            let mut result_keys = Vec::with_capacity(count);
            for idx in 0..count {
                let info = surface.uia_search_result_info_of(idx);
                let id = ff_ui_core::uia::semantic_list_item_identity(&info);
                let item_key = UiaNodeKey::new(UiaSurfaceNamespace::Browse, scope, id);
                let bounds_dip = surface
                    .uia_search_result_rect(idx)
                    .map(|r| {
                        RectF::new(
                            r.left as f32 / dpi_scale,
                            r.top as f32 / dpi_scale,
                            r.right as f32 / dpi_scale,
                            r.bottom as f32 / dpi_scale,
                        )
                    })
                    .unwrap_or_default();
                let has_focus = info.focused && surface.uia_search_has_keyboard_focus();
                if has_focus {
                    focus_key = Some(item_key);
                }
                result_keys.push(item_key);
                nodes.push(UiaNodeDescriptor {
                    key: item_key,
                    control_type: UIA_ListItemControlTypeId.0,
                    name: info.name.clone(),
                    automation_id: format!("Search.Result.{idx}"),
                    help_text: info.description.clone(),
                    bounds_dip,
                    is_offscreen: surface.uia_search_result_offscreen(idx),
                    is_keyboard_focusable: true,
                    has_keyboard_focus: has_focus,
                    supports_selection_item: true,
                    is_selected: info.selected,
                    supports_invoke: true,
                    supports_scroll_item: true,
                    parent: Some(list_key),
                    action_binding: UiaActionBinding::SearchItem {
                        pane: 0,
                        scope_hash: scope,
                        index: idx,
                        identity: id,
                    },
                    ..Default::default()
                });
            }
            root_children.push(list_key);
            nodes.push(UiaNodeDescriptor {
                key: list_key,
                control_type: UIA_ListControlTypeId.0,
                name: "Search Results".to_owned(),
                automation_id: "Search.Results".to_owned(),
                supports_selection: true,
                can_select_multiple: true,
                parent: Some(root_key),
                children: result_keys,
                ..Default::default()
            });
        }

        let root_desc = UiaNodeDescriptor {
            key: root_key,
            control_type: UIA_WindowControlTypeId.0,
            name: "FastFiles".to_owned(),
            automation_id: "FastFiles.Root".to_owned(),
            bounds_dip: window_bounds_dip,
            is_keyboard_focusable: true,
            has_keyboard_focus: focus_key.is_none() && geom.keyboard_focus,
            children: root_children,
            ..Default::default()
        };

        self.replace_tree(dpi_scale, root_desc, nodes, focus_key);
    }
}

impl UiaProviderModel for UiaTreeSnapshot {
    fn hwnd(&self) -> HWND {
        HWND(self.hwnd as *mut c_void)
    }

    fn dpi_scale(&self) -> f32 {
        self.data.read().dpi_scale
    }

    fn owner_state(&self) -> &UiaOwnerStatePtr {
        &self.owner_state
    }

    fn generation(&self) -> u64 {
        self.data.read().generation
    }

    fn is_same_since(&self, key: UiaNodeKey, generation: u64) -> bool {
        self.data
            .read()
            .nodes
            .get(&key)
            .is_some_and(|n| n.since <= generation)
    }

    fn root_key(&self) -> UiaNodeKey {
        self.data.read().root_key
    }

    fn focus_key(&self) -> Option<UiaNodeKey> {
        self.data.read().focus_key
    }

    fn resolve_node(&self, key: UiaNodeKey) -> Option<Arc<UiaNodeDescriptor>> {
        let guard = self.data.read();
        let entry = guard.nodes.get(&key)?;
        if entry.desc.key == key {
            Some(Arc::clone(&entry.desc))
        } else {
            None
        }
    }

    fn resolve_node_state(&self, key: UiaNodeKey) -> Option<UiaResolvedNode> {
        let guard = self.data.read();
        let entry = guard.nodes.get(&key)?;
        if entry.desc.key != key {
            return None;
        }
        let is_selected = guard.selected_keys.contains(&key);
        let has_keyboard_focus = if key == guard.root_key {
            guard.focus_key.is_none() && guard.root_has_keyboard_focus
        } else {
            guard.focus_key == Some(key)
        };
        Some(UiaResolvedNode {
            desc: Arc::clone(&entry.desc),
            is_selected,
            has_keyboard_focus,
        })
    }

    fn navigate_neighbor(
        &self,
        key: UiaNodeKey,
        expected_generation: Option<u64>,
        direction: NavigateDirection,
    ) -> UiaNavigateOutcome {
        let guard = self.data.read();
        let Some(entry) = guard.nodes.get(&key) else {
            return UiaNavigateOutcome::Stale;
        };
        if expected_generation.is_some_and(|expected| entry.since > expected) {
            return UiaNavigateOutcome::Stale;
        }
        self.metrics.navigate_steps.fetch_add(1, Ordering::Relaxed);
        let target = if direction == NavigateDirection_Parent {
            entry.desc.parent
        } else if direction == NavigateDirection_FirstChild {
            entry.first_child
        } else if direction == NavigateDirection_LastChild {
            entry.last_child
        } else if direction == NavigateDirection_NextSibling {
            entry.next_sibling
        } else if direction == NavigateDirection_PreviousSibling {
            entry.prev_sibling
        } else {
            None
        };
        let verified_target = target.filter(|k| guard.nodes.contains_key(k));
        UiaNavigateOutcome::Live {
            target: verified_target,
            generation: guard.generation,
        }
    }

    fn node_from_client_dip(&self, x_dip: f32, y_dip: f32) -> Option<UiaNodeKey> {
        let guard = self.data.read();
        let mut best: Option<(usize, f64, usize, UiaNodeKey)> = None;
        for (idx, &key) in guard.order.iter().enumerate() {
            let Some(entry) = guard.nodes.get(&key) else {
                continue;
            };
            let node = &entry.desc;
            if node.is_offscreen || !node.bounds_dip.contains(x_dip, y_dip) {
                continue;
            }
            let mut depth = 0usize;
            let mut cursor = node.parent;
            while let Some(parent_key) = cursor {
                if depth >= 64 {
                    break;
                }
                depth += 1;
                cursor = guard.nodes.get(&parent_key).and_then(|p| p.desc.parent);
            }
            let area = f64::from(node.bounds_dip.width()) * f64::from(node.bounds_dip.height());
            let is_better = match best {
                None => true,
                Some((best_depth, best_area, best_idx, _)) => {
                    if depth != best_depth {
                        depth > best_depth
                    } else if (area - best_area).abs() > 1e-3 {
                        area < best_area
                    } else {
                        idx > best_idx
                    }
                }
            };
            if is_better {
                best = Some((depth, area, idx, key));
            }
        }
        best.map(|(_, _, _, key)| key)
    }

    fn selected_children(&self, container_key: UiaNodeKey) -> Vec<UiaNodeKey> {
        let guard = self.data.read();
        guard
            .selected_by_container
            .get(&container_key)
            .cloned()
            .unwrap_or_default()
    }

    fn selection_container(&self, item_key: UiaNodeKey) -> Option<UiaNodeKey> {
        let guard = self.data.read();
        let mut cursor = guard.nodes.get(&item_key)?.desc.parent;
        while let Some(parent_key) = cursor {
            let parent = &guard.nodes.get(&parent_key)?.desc;
            if parent.supports_selection {
                return Some(parent_key);
            }
            cursor = parent.parent;
        }
        None
    }
}

/// Shared advise-events state updated via `IRawElementProviderAdviseEvents`.
#[derive(Default)]
pub struct UiaAdvisedEvents {
    events: Mutex<HashSet<i32>>,
    properties: Mutex<HashSet<i32>>,
    any_listening: AtomicBool,
}

impl UiaAdvisedEvents {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&self, event_id: i32, prop_ids: &[i32]) {
        self.events.lock().insert(event_id);
        if !prop_ids.is_empty() {
            let mut props = self.properties.lock();
            for &id in prop_ids {
                props.insert(id);
            }
        }
        self.any_listening.store(true, Ordering::Release);
    }

    pub fn remove(&self, event_id: i32, prop_ids: &[i32]) {
        let mut events = self.events.lock();
        events.remove(&event_id);
        let mut props = self.properties.lock();
        for &id in prop_ids {
            props.remove(&id);
        }
        let non_empty = !events.is_empty() || !props.is_empty();
        self.any_listening.store(non_empty, Ordering::Release);
    }

    #[must_use]
    pub fn is_advised(&self, event_id: i32) -> bool {
        self.events.lock().contains(&event_id)
    }

    #[must_use]
    pub fn has_any_listeners(&self) -> bool {
        self.any_listening.load(Ordering::Acquire)
    }
}

fn read_safearray_i32(psa: *const SAFEARRAY) -> Vec<i32> {
    if psa.is_null() {
        return Vec::new();
    }
    // SAFETY: Reading bounds and element data from a valid 1D `VT_I4` SAFEARRAY passed by UIA.
    unsafe {
        let Ok(lb) = windows::Win32::System::Ole::SafeArrayGetLBound(psa, 1) else {
            return Vec::new();
        };
        let Ok(ub) = windows::Win32::System::Ole::SafeArrayGetUBound(psa, 1) else {
            return Vec::new();
        };
        if ub < lb {
            return Vec::new();
        }
        let count = (ub - lb + 1).clamp(0, 4096) as usize;
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let idx = lb + i as i32;
            let mut val = 0i32;
            if windows::Win32::System::Ole::SafeArrayGetElement(
                psa,
                &raw const idx,
                (&raw mut val).cast(),
            )
            .is_ok()
            {
                out.push(val);
            }
        }
        out
    }
}

fn make_provider_for_key(
    key: UiaNodeKey,
    generation: u64,
    model: Arc<dyn UiaProviderModel>,
    channel: Arc<UiaMutationChannel>,
    advised: Arc<UiaAdvisedEvents>,
) -> IRawElementProviderFragment {
    if key == model.root_key() {
        let root = UiaRootProvider {
            model,
            channel,
            advised,
        };
        let com: IRawElementProviderFragmentRoot = root.into();
        com.cast().expect("UiaRootProvider implements Fragment")
    } else {
        let elem = UiaElementProvider {
            key,
            generation,
            fragment_lifetime: Arc::new(UiaOwnerState::new()),
            model,
            channel,
            advised,
        };
        elem.into()
    }
}

fn resolve_property_value(node: &UiaResolvedNode, property_id: UIA_PROPERTY_ID) -> VARIANT {
    let desc = &node.desc;
    if property_id == UIA_ControlTypePropertyId {
        VARIANT::from(desc.control_type)
    } else if property_id == UIA_NamePropertyId {
        VARIANT::from(desc.name.as_str())
    } else if property_id == UIA_AutomationIdPropertyId && !desc.automation_id.is_empty() {
        VARIANT::from(desc.automation_id.as_str())
    } else if property_id == UIA_HelpTextPropertyId && !desc.help_text.is_empty() {
        VARIANT::from(desc.help_text.as_str())
    } else if property_id == UIA_ClassNamePropertyId && !desc.class_name.is_empty() {
        VARIANT::from(desc.class_name.as_str())
    } else if property_id == UIA_ItemTypePropertyId && !desc.item_type.is_empty() {
        VARIANT::from(desc.item_type.as_str())
    } else if property_id == UIA_ItemStatusPropertyId && !desc.item_status.is_empty() {
        VARIANT::from(desc.item_status.as_str())
    } else if property_id == UIA_IsEnabledPropertyId {
        VARIANT::from(desc.is_enabled)
    } else if property_id == UIA_IsOffscreenPropertyId {
        VARIANT::from(desc.is_offscreen)
    } else if property_id == UIA_IsKeyboardFocusablePropertyId {
        VARIANT::from(desc.is_keyboard_focusable)
    } else if property_id == UIA_HasKeyboardFocusPropertyId {
        VARIANT::from(node.has_keyboard_focus)
    } else if property_id == UIA_IsControlElementPropertyId {
        VARIANT::from(desc.is_control_element)
    } else if property_id == UIA_IsContentElementPropertyId {
        VARIANT::from(desc.is_content_element)
    } else if property_id == UIA_IsSelectionPatternAvailablePropertyId {
        VARIANT::from(desc.supports_selection)
    } else if property_id == UIA_IsSelectionItemPatternAvailablePropertyId {
        VARIANT::from(desc.supports_selection_item)
    } else if property_id == UIA_IsInvokePatternAvailablePropertyId {
        VARIANT::from(desc.supports_invoke)
    } else if property_id == UIA_IsScrollItemPatternAvailablePropertyId {
        VARIANT::from(desc.supports_scroll_item)
    } else if property_id == UIA_IsExpandCollapsePatternAvailablePropertyId {
        VARIANT::from(desc.supports_expand_collapse)
    } else {
        VARIANT::default()
    }
}

fn navigate_node(
    key: UiaNodeKey,
    expected_generation: Option<u64>,
    direction: NavigateDirection,
    model: &Arc<dyn UiaProviderModel>,
    channel: &Arc<UiaMutationChannel>,
    advised: &Arc<UiaAdvisedEvents>,
) -> Result<IRawElementProviderFragment> {
    if !model.owner_state().is_alive() {
        return err_not_available();
    }
    match model.navigate_neighbor(key, expected_generation, direction) {
        UiaNavigateOutcome::Stale => err_not_available(),
        UiaNavigateOutcome::Live { target: None, .. } => err_ok_null(),
        UiaNavigateOutcome::Live {
            target: Some(target_key),
            generation,
        } => Ok(make_provider_for_key(
            target_key,
            generation,
            Arc::clone(model),
            Arc::clone(channel),
            Arc::clone(advised),
        )),
    }
}

fn dispatch_mutation(
    desc: &UiaNodeDescriptor,
    generation: u64,
    kind: UiaNodeMutationKind,
    model: &Arc<dyn UiaProviderModel>,
    channel: &Arc<UiaMutationChannel>,
    fragment_lifetime: Option<UiaOwnerStatePtr>,
) -> Result<()> {
    let owner_lifetime = Some(Arc::clone(model.owner_state()));
    let mutation = match &desc.action_binding {
        UiaActionBinding::Browse {
            pane,
            column,
            row,
            path_hash,
            item_hash,
        } => {
            let browse_kind = match kind {
                UiaNodeMutationKind::Select => Some(UiaBrowseActionKind::Select),
                UiaNodeMutationKind::AddToSelection => Some(UiaBrowseActionKind::AddSelection),
                UiaNodeMutationKind::RemoveFromSelection => {
                    Some(UiaBrowseActionKind::RemoveSelection)
                }
                UiaNodeMutationKind::Invoke | UiaNodeMutationKind::Expand => {
                    Some(UiaBrowseActionKind::Invoke)
                }
                UiaNodeMutationKind::ScrollIntoView => Some(UiaBrowseActionKind::ScrollItem),
                UiaNodeMutationKind::SetFocus => Some(UiaBrowseActionKind::FocusItem),
                UiaNodeMutationKind::Collapse => None,
            };
            match browse_kind {
                Some(bk) => UiaQueuedMutation::Browse(UiaBrowseActionRequest {
                    kind: bk,
                    pane: *pane,
                    column: *column,
                    row: *row,
                    path_hash: *path_hash,
                    item_hash: *item_hash,
                    owner_lifetime,
                    fragment_lifetime,
                }),
                None => UiaQueuedMutation::Node {
                    key: desc.key,
                    kind,
                },
            }
        }
        UiaActionBinding::HomeItem {
            pane,
            global_index,
            section_kind,
            index_in_section,
            value_hash,
        } if kind == UiaNodeMutationKind::Invoke => UiaQueuedMutation::Home(UiaHomeActionRequest {
            kind: UiaHomeActionKind::InvokeItem,
            pane: *pane,
            global_index: *global_index,
            section_kind: *section_kind,
            index_in_section: *index_in_section,
            value_hash: *value_hash,
            clear_kind: 0,
            owner_lifetime,
            fragment_lifetime,
        }),
        UiaActionBinding::HomeClear {
            pane,
            section_kind,
            clear_kind,
        } if kind == UiaNodeMutationKind::Invoke => UiaQueuedMutation::Home(UiaHomeActionRequest {
            kind: UiaHomeActionKind::ClearSection,
            pane: *pane,
            global_index: -1,
            section_kind: *section_kind,
            index_in_section: -1,
            value_hash: 0,
            clear_kind: *clear_kind,
            owner_lifetime,
            fragment_lifetime,
        }),
        UiaActionBinding::SearchItem {
            pane,
            scope_hash,
            index,
            identity,
        } => {
            let list_action = match kind {
                UiaNodeMutationKind::Select | UiaNodeMutationKind::AddToSelection => Some(0),
                UiaNodeMutationKind::RemoveFromSelection => Some(1),
                UiaNodeMutationKind::SetFocus => Some(2),
                UiaNodeMutationKind::ScrollIntoView => Some(3),
                UiaNodeMutationKind::Invoke => Some(4),
                _ => None,
            };
            match list_action {
                Some(action) => UiaQueuedMutation::List {
                    pane: *pane,
                    scope_hash: *scope_hash,
                    index: *index,
                    identity: *identity,
                    action,
                },
                None => UiaQueuedMutation::Node {
                    key: desc.key,
                    kind,
                },
            }
        }
        UiaActionBinding::ListHeader { index, identity } if kind == UiaNodeMutationKind::Invoke => {
            UiaQueuedMutation::ListHeader {
                index: *index,
                identity: *identity,
            }
        }
        _ => UiaQueuedMutation::Node {
            key: desc.key,
            kind,
        },
    };
    let _ = channel.post_from(Some((desc.key, generation)), mutation);
    Ok(())
}

/// Root UIA COM provider attached to the FastFiles shell `HWND` (`WM_GETOBJECT`).
#[implement(
    IRawElementProviderSimple,
    IRawElementProviderFragment,
    IRawElementProviderFragmentRoot,
    IRawElementProviderAdviseEvents
)]
pub struct UiaRootProvider {
    model: Arc<dyn UiaProviderModel>,
    channel: Arc<UiaMutationChannel>,
    advised: Arc<UiaAdvisedEvents>,
}

impl UiaRootProvider {
    #[must_use]
    pub fn new(
        model: Arc<dyn UiaProviderModel>,
        channel: Arc<UiaMutationChannel>,
        advised: Arc<UiaAdvisedEvents>,
    ) -> Self {
        Self {
            model,
            channel,
            advised,
        }
    }

    #[must_use]
    pub fn advised_events(&self) -> &Arc<UiaAdvisedEvents> {
        &self.advised
    }

    #[must_use]
    pub fn create_provider_for_key(&self, key: UiaNodeKey) -> Option<IRawElementProviderSimple> {
        if !self.model.owner_state().is_alive() || self.model.resolve_node(key).is_none() {
            return None;
        }
        let frag = make_provider_for_key(
            key,
            self.model.generation(),
            Arc::clone(&self.model),
            Arc::clone(&self.channel),
            Arc::clone(&self.advised),
        );
        frag.cast().ok()
    }

    fn verify_live(&self) -> Result<UiaResolvedNode> {
        if !self.model.owner_state().is_alive() {
            return err_not_available();
        }
        let root_key = self.model.root_key();
        match self.model.resolve_node_state(root_key) {
            Some(node) => Ok(node),
            None => err_not_available(),
        }
    }
}

impl IRawElementProviderSimple_Impl for UiaRootProvider_Impl {
    fn ProviderOptions(&self) -> Result<ProviderOptions> {
        let _ = self.verify_live()?;
        Ok(ProviderOptions_ServerSideProvider | ProviderOptions_UseComThreading)
    }

    fn GetPatternProvider(&self, _patternid: UIA_PATTERN_ID) -> Result<IUnknown> {
        let _ = self.verify_live()?;
        err_ok_null()
    }

    fn GetPropertyValue(&self, propertyid: UIA_PROPERTY_ID) -> Result<VARIANT> {
        let node = self.verify_live()?;
        Ok(resolve_property_value(&node, propertyid))
    }

    fn HostRawElementProvider(&self) -> Result<IRawElementProviderSimple> {
        let _ = self.verify_live()?;
        let hwnd = self.model.hwnd();
        if hwnd.0.is_null() {
            return err_ok_null();
        }
        // SAFETY: Validating `hwnd` before asking UIA for its default HWND host provider.
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() {
                return err_not_available();
            }
            UiaHostProviderFromHwnd(hwnd)
        }
    }
}

impl IRawElementProviderFragment_Impl for UiaRootProvider_Impl {
    fn Navigate(&self, direction: NavigateDirection) -> Result<IRawElementProviderFragment> {
        let node = self.verify_live()?;
        if direction == NavigateDirection_Parent
            || direction == NavigateDirection_NextSibling
            || direction == NavigateDirection_PreviousSibling
        {
            return err_ok_null();
        }
        navigate_node(
            node.desc.key,
            None,
            direction,
            &self.model,
            &self.channel,
            &self.advised,
        )
    }

    fn GetRuntimeId(&self) -> Result<*mut SAFEARRAY> {
        let node = self.verify_live()?;
        make_runtime_id_safearray(node.desc.key)
    }

    fn BoundingRectangle(&self) -> Result<UiaRect> {
        let node = self.verify_live()?;
        Ok(client_dip_to_screen_uia_rect(
            self.model.hwnd(),
            node.desc.bounds_dip,
            self.model.dpi_scale(),
        ))
    }

    fn GetEmbeddedFragmentRoots(&self) -> Result<*mut SAFEARRAY> {
        let _ = self.verify_live()?;
        err_ok_null()
    }

    fn SetFocus(&self) -> Result<()> {
        let node = self.verify_live()?;
        dispatch_mutation(
            &node.desc,
            self.model.generation(),
            UiaNodeMutationKind::SetFocus,
            &self.model,
            &self.channel,
            None,
        )
    }

    fn FragmentRoot(&self) -> Result<IRawElementProviderFragmentRoot> {
        let _ = self.verify_live()?;
        let root_ref =
            ComObjectInterface::<IRawElementProviderFragmentRoot>::as_interface_ref(self);
        Ok((*root_ref).clone())
    }
}

impl IRawElementProviderFragmentRoot_Impl for UiaRootProvider_Impl {
    fn ElementProviderFromPoint(&self, x: f64, y: f64) -> Result<IRawElementProviderFragment> {
        let node = self.verify_live()?;
        let hwnd = self.model.hwnd();
        let scale = f64::from(self.model.dpi_scale().max(0.01));
        let mut origin = POINT { x: 0, y: 0 };
        if !hwnd.0.is_null() {
            // SAFETY: Translating physical screen `(x, y)` to client DIPs via `ClientToScreen`.
            unsafe {
                if IsWindow(Some(hwnd)).as_bool() {
                    let _ = ClientToScreen(hwnd, &mut origin);
                }
            }
        }
        let x_dip = ((x - f64::from(origin.x)) / scale) as f32;
        let y_dip = ((y - f64::from(origin.y)) / scale) as f32;
        let hit_key = self
            .model
            .node_from_client_dip(x_dip, y_dip)
            .unwrap_or(node.desc.key);
        Ok(make_provider_for_key(
            hit_key,
            self.model.generation(),
            Arc::clone(&self.model),
            Arc::clone(&self.channel),
            Arc::clone(&self.advised),
        ))
    }

    fn GetFocus(&self) -> Result<IRawElementProviderFragment> {
        let _ = self.verify_live()?;
        if let Some(focus_key) = self.model.focus_key()
            && self.model.resolve_node(focus_key).is_some()
        {
            return Ok(make_provider_for_key(
                focus_key,
                self.model.generation(),
                Arc::clone(&self.model),
                Arc::clone(&self.channel),
                Arc::clone(&self.advised),
            ));
        }
        err_ok_null()
    }
}

impl IRawElementProviderAdviseEvents_Impl for UiaRootProvider_Impl {
    fn AdviseEventAdded(&self, eventid: UIA_EVENT_ID, propertyids: *const SAFEARRAY) -> Result<()> {
        let _ = self.verify_live()?;
        let props = read_safearray_i32(propertyids);
        self.advised.add(eventid.0, &props);
        Ok(())
    }

    fn AdviseEventRemoved(
        &self,
        eventid: UIA_EVENT_ID,
        propertyids: *const SAFEARRAY,
    ) -> Result<()> {
        let _ = self.verify_live()?;
        let props = read_safearray_i32(propertyids);
        self.advised.remove(eventid.0, &props);
        Ok(())
    }
}

/// Child UIA COM fragment/item provider supporting Selection, SelectionItem,
/// Invoke, ScrollItem, and ExpandCollapse patterns with per-call FNV-1a and
/// structural generation verification.
#[implement(
    IRawElementProviderSimple,
    IRawElementProviderFragment,
    ISelectionProvider,
    ISelectionItemProvider,
    IInvokeProvider,
    IScrollItemProvider,
    IExpandCollapseProvider
)]
pub struct UiaElementProvider {
    key: UiaNodeKey,
    generation: u64,
    fragment_lifetime: UiaOwnerStatePtr,
    model: Arc<dyn UiaProviderModel>,
    channel: Arc<UiaMutationChannel>,
    advised: Arc<UiaAdvisedEvents>,
}

impl UiaElementProvider {
    fn verify_live(&self) -> Result<UiaResolvedNode> {
        if !self.model.owner_state().is_alive() || !self.fragment_lifetime.is_alive() {
            return err_not_available();
        }
        if !self.model.is_same_since(self.key, self.generation) {
            return err_not_available();
        }
        let Some(node) = self.model.resolve_node_state(self.key) else {
            return err_not_available();
        };
        if node.desc.key != self.key {
            return err_not_available();
        }
        Ok(node)
    }
}

impl IRawElementProviderSimple_Impl for UiaElementProvider_Impl {
    fn ProviderOptions(&self) -> Result<ProviderOptions> {
        let _ = self.verify_live()?;
        Ok(ProviderOptions_ServerSideProvider | ProviderOptions_UseComThreading)
    }

    fn GetPatternProvider(&self, patternid: UIA_PATTERN_ID) -> Result<IUnknown> {
        let node = self.verify_live()?;
        let desc = &node.desc;
        if patternid == UIA_SelectionPatternId && desc.supports_selection {
            let p: ISelectionProvider =
                (*ComObjectInterface::<ISelectionProvider>::as_interface_ref(self)).clone();
            p.cast()
        } else if patternid == UIA_SelectionItemPatternId && desc.supports_selection_item {
            let p: ISelectionItemProvider =
                (*ComObjectInterface::<ISelectionItemProvider>::as_interface_ref(self)).clone();
            p.cast()
        } else if patternid == UIA_InvokePatternId && desc.supports_invoke {
            let p: IInvokeProvider =
                (*ComObjectInterface::<IInvokeProvider>::as_interface_ref(self)).clone();
            p.cast()
        } else if patternid == UIA_ScrollItemPatternId && desc.supports_scroll_item {
            let p: IScrollItemProvider =
                (*ComObjectInterface::<IScrollItemProvider>::as_interface_ref(self)).clone();
            p.cast()
        } else if patternid == UIA_ExpandCollapsePatternId && desc.supports_expand_collapse {
            let p: IExpandCollapseProvider =
                (*ComObjectInterface::<IExpandCollapseProvider>::as_interface_ref(self)).clone();
            p.cast()
        } else {
            err_ok_null()
        }
    }

    fn GetPropertyValue(&self, propertyid: UIA_PROPERTY_ID) -> Result<VARIANT> {
        let node = self.verify_live()?;
        Ok(resolve_property_value(&node, propertyid))
    }

    fn HostRawElementProvider(&self) -> Result<IRawElementProviderSimple> {
        let _ = self.verify_live()?;
        err_ok_null()
    }
}

impl IRawElementProviderFragment_Impl for UiaElementProvider_Impl {
    fn Navigate(&self, direction: NavigateDirection) -> Result<IRawElementProviderFragment> {
        if !self.fragment_lifetime.is_alive() {
            return err_not_available();
        }
        navigate_node(
            self.key,
            Some(self.generation),
            direction,
            &self.model,
            &self.channel,
            &self.advised,
        )
    }

    fn GetRuntimeId(&self) -> Result<*mut SAFEARRAY> {
        let node = self.verify_live()?;
        make_runtime_id_safearray(node.desc.key)
    }

    fn BoundingRectangle(&self) -> Result<UiaRect> {
        let node = self.verify_live()?;
        Ok(client_dip_to_screen_uia_rect(
            self.model.hwnd(),
            node.desc.bounds_dip,
            self.model.dpi_scale(),
        ))
    }

    fn GetEmbeddedFragmentRoots(&self) -> Result<*mut SAFEARRAY> {
        let _ = self.verify_live()?;
        err_ok_null()
    }

    fn SetFocus(&self) -> Result<()> {
        let node = self.verify_live()?;
        dispatch_mutation(
            &node.desc,
            self.generation,
            UiaNodeMutationKind::SetFocus,
            &self.model,
            &self.channel,
            Some(Arc::clone(&self.fragment_lifetime)),
        )
    }

    fn FragmentRoot(&self) -> Result<IRawElementProviderFragmentRoot> {
        let _ = self.verify_live()?;
        let root = UiaRootProvider {
            model: Arc::clone(&self.model),
            channel: Arc::clone(&self.channel),
            advised: Arc::clone(&self.advised),
        };
        Ok(root.into())
    }
}

impl ISelectionProvider_Impl for UiaElementProvider_Impl {
    fn GetSelection(&self) -> Result<*mut SAFEARRAY> {
        let node = self.verify_live()?;
        if !node.desc.supports_selection {
            return err_not_available();
        }
        // The container may be older than its items, so they are published in the current
        // generation. It is read first: an item replaced meanwhile is then rejected.
        let generation = self.model.generation();
        let selected_keys = self.model.selected_children(node.desc.key);
        let mut providers = Vec::with_capacity(selected_keys.len());
        for child_key in selected_keys {
            if self.model.resolve_node(child_key).is_some() {
                let frag = make_provider_for_key(
                    child_key,
                    generation,
                    Arc::clone(&self.model),
                    Arc::clone(&self.channel),
                    Arc::clone(&self.advised),
                );
                if let Ok(simple) = frag.cast::<IRawElementProviderSimple>() {
                    providers.push(simple);
                }
            }
        }
        make_unknown_safearray(&providers)
    }

    fn CanSelectMultiple(&self) -> Result<BOOL> {
        let node = self.verify_live()?;
        Ok(BOOL::from(node.desc.can_select_multiple))
    }

    fn IsSelectionRequired(&self) -> Result<BOOL> {
        let node = self.verify_live()?;
        Ok(BOOL::from(node.desc.is_selection_required))
    }
}

impl ISelectionItemProvider_Impl for UiaElementProvider_Impl {
    fn Select(&self) -> Result<()> {
        let node = self.verify_live()?;
        if !node.desc.supports_selection_item {
            return err_not_available();
        }
        dispatch_mutation(
            &node.desc,
            self.generation,
            UiaNodeMutationKind::Select,
            &self.model,
            &self.channel,
            Some(Arc::clone(&self.fragment_lifetime)),
        )
    }

    fn AddToSelection(&self) -> Result<()> {
        let node = self.verify_live()?;
        if !node.desc.supports_selection_item {
            return err_not_available();
        }
        dispatch_mutation(
            &node.desc,
            self.generation,
            UiaNodeMutationKind::AddToSelection,
            &self.model,
            &self.channel,
            Some(Arc::clone(&self.fragment_lifetime)),
        )
    }

    fn RemoveFromSelection(&self) -> Result<()> {
        let node = self.verify_live()?;
        if !node.desc.supports_selection_item {
            return err_not_available();
        }
        dispatch_mutation(
            &node.desc,
            self.generation,
            UiaNodeMutationKind::RemoveFromSelection,
            &self.model,
            &self.channel,
            Some(Arc::clone(&self.fragment_lifetime)),
        )
    }

    fn IsSelected(&self) -> Result<BOOL> {
        let node = self.verify_live()?;
        if !node.desc.supports_selection_item {
            return err_not_available();
        }
        Ok(BOOL::from(node.is_selected))
    }

    fn SelectionContainer(&self) -> Result<IRawElementProviderSimple> {
        let node = self.verify_live()?;
        if !node.desc.supports_selection_item {
            return err_not_available();
        }
        let generation = self.model.generation();
        let Some(container_key) = self.model.selection_container(node.desc.key) else {
            return err_ok_null();
        };
        let frag = make_provider_for_key(
            container_key,
            generation,
            Arc::clone(&self.model),
            Arc::clone(&self.channel),
            Arc::clone(&self.advised),
        );
        frag.cast()
    }
}

impl IInvokeProvider_Impl for UiaElementProvider_Impl {
    fn Invoke(&self) -> Result<()> {
        let node = self.verify_live()?;
        if !node.desc.supports_invoke {
            return err_not_available();
        }
        dispatch_mutation(
            &node.desc,
            self.generation,
            UiaNodeMutationKind::Invoke,
            &self.model,
            &self.channel,
            Some(Arc::clone(&self.fragment_lifetime)),
        )
    }
}

impl IScrollItemProvider_Impl for UiaElementProvider_Impl {
    fn ScrollIntoView(&self) -> Result<()> {
        let node = self.verify_live()?;
        if !node.desc.supports_scroll_item {
            return err_not_available();
        }
        dispatch_mutation(
            &node.desc,
            self.generation,
            UiaNodeMutationKind::ScrollIntoView,
            &self.model,
            &self.channel,
            Some(Arc::clone(&self.fragment_lifetime)),
        )
    }
}

impl IExpandCollapseProvider_Impl for UiaElementProvider_Impl {
    fn Expand(&self) -> Result<()> {
        let node = self.verify_live()?;
        if !node.desc.supports_expand_collapse {
            return err_not_available();
        }
        dispatch_mutation(
            &node.desc,
            self.generation,
            UiaNodeMutationKind::Expand,
            &self.model,
            &self.channel,
            Some(Arc::clone(&self.fragment_lifetime)),
        )
    }

    fn Collapse(&self) -> Result<()> {
        let node = self.verify_live()?;
        if !node.desc.supports_expand_collapse {
            return err_not_available();
        }
        dispatch_mutation(
            &node.desc,
            self.generation,
            UiaNodeMutationKind::Collapse,
            &self.model,
            &self.channel,
            Some(Arc::clone(&self.fragment_lifetime)),
        )
    }

    fn ExpandCollapseState(&self) -> Result<ExpandCollapseState> {
        let node = self.verify_live()?;
        if !node.desc.supports_expand_collapse {
            return err_not_available();
        }
        Ok(node.desc.expand_collapse_state)
    }
}

/// Returns `true` if `msg`/`lparam` is a genuine UI Automation root provider request
/// (`WM_GETOBJECT` with `UiaRootObjectId`), ignoring unrelated MSAA/OBJID requests.
#[must_use]
pub fn is_wm_getobject_uia_root(msg: u32, lparam: LPARAM) -> bool {
    msg == WM_GETOBJECT && (lparam.0 as i32) == UiaRootObjectId
}

/// Handles `WM_GETOBJECT` by returning `Some(LRESULT)` via `UiaReturnRawElementProvider`
/// when `lparam == UiaRootObjectId` and `owner_state.is_alive()`.
#[must_use]
pub fn handle_wm_getobject(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    owner_state: &UiaOwnerState,
    root_provider: &IRawElementProviderSimple,
) -> Option<LRESULT> {
    if msg != WM_GETOBJECT || (lparam.0 as i32) != UiaRootObjectId || !owner_state.is_alive() {
        return None;
    }
    // SAFETY: Returning the live root UIA provider for `WM_GETOBJECT` (`UiaRootObjectId`).
    let lres = unsafe { UiaReturnRawElementProvider(hwnd, wparam, lparam, root_provider) };
    Some(lres)
}

/// Retires `owner_state` and disconnects `root_provider` during `WM_DESTROY`.
pub fn disconnect_uia_provider(
    owner_state: &UiaOwnerState,
    root_provider: Option<&IRawElementProviderSimple>,
) {
    owner_state.retire();
    if let Some(provider) = root_provider {
        // SAFETY: `provider` is a valid server-side UIA provider being disconnected on teardown.
        unsafe {
            let _ = UiaDisconnectProvider(provider);
        }
    }
}

/// Raises a Win32 UIA event notification from a [`UiaEventNotification`] *after*
/// all model locks have been released.
pub fn raise_uia_notification(
    root: &IRawElementProviderSimple,
    target: Option<&IRawElementProviderSimple>,
    runtime_id: Option<&mut [i32]>,
    notification: &UiaEventNotification,
) {
    // SAFETY: `UiaClientsAreListening` avoids unnecessary COM marshaling when no AT is attached.
    if !unsafe { UiaClientsAreListening().as_bool() } {
        return;
    }
    let provider = target.unwrap_or(root);
    // SAFETY: Caller invokes this outside any internal model locks.
    unsafe {
        match notification.kind {
            UiaEventKind::FocusChanged => {
                let _ = UiaRaiseAutomationEvent(provider, UIA_AutomationFocusChangedEventId);
            }
            UiaEventKind::SelectionInvalidated => {
                let _ = UiaRaiseAutomationEvent(provider, UIA_Selection_InvalidatedEventId);
            }
            UiaEventKind::ElementAddedToSelection => {
                let _ = UiaRaiseAutomationEvent(
                    provider,
                    UIA_SelectionItem_ElementAddedToSelectionEventId,
                );
            }
            UiaEventKind::ElementRemovedFromSelection => {
                let _ = UiaRaiseAutomationEvent(
                    provider,
                    UIA_SelectionItem_ElementRemovedFromSelectionEventId,
                );
            }
            UiaEventKind::Invoked => {
                let _ = UiaRaiseAutomationEvent(provider, UIA_Invoke_InvokedEventId);
            }
            UiaEventKind::StructureChanged => {
                if let Some(rid) = runtime_id {
                    let _ = UiaRaiseStructureChangedEvent(
                        provider,
                        StructureChangeType_ChildrenInvalidated,
                        rid.as_mut_ptr(),
                        rid.len() as i32,
                    );
                }
            }
            UiaEventKind::StructureBulkRemoved => {
                if let Some(rid) = runtime_id {
                    let _ = UiaRaiseStructureChangedEvent(
                        provider,
                        StructureChangeType_ChildrenBulkRemoved,
                        rid.as_mut_ptr(),
                        rid.len() as i32,
                    );
                }
            }
            UiaEventKind::StructureBulkAdded => {
                if let Some(rid) = runtime_id {
                    let _ = UiaRaiseStructureChangedEvent(
                        provider,
                        StructureChangeType_ChildrenBulkAdded,
                        rid.as_mut_ptr(),
                        rid.len() as i32,
                    );
                }
            }
            UiaEventKind::PropertyChanged => {
                let prop_id = UIA_PROPERTY_ID(notification.property_id);
                let (old_v, new_v) = if !notification.property_old_text.is_empty()
                    || !notification.property_new_text.is_empty()
                {
                    (
                        VARIANT::from(notification.property_old_text.as_str()),
                        VARIANT::from(notification.property_new_text.as_str()),
                    )
                } else {
                    (
                        VARIANT::from(notification.property_old_value),
                        VARIANT::from(notification.property_new_value),
                    )
                };
                let _ = UiaRaiseAutomationPropertyChangedEvent(provider, prop_id, &old_v, &new_v);
            }
        }
    }
}

/// Wires a [`UiaEventRouter`] to dispatch post-lock UIA notifications to `root_provider` / `model`.
pub fn bind_uia_event_router(
    router: &mut UiaEventRouter,
    model: Arc<dyn UiaProviderModel>,
    channel: Arc<UiaMutationChannel>,
    advised: Arc<UiaAdvisedEvents>,
) {
    router.set(move |notification| {
        if !model.owner_state().is_alive() {
            return;
        }
        let root: IRawElementProviderSimple = UiaRootProvider::new(
            Arc::clone(&model),
            Arc::clone(&channel),
            Arc::clone(&advised),
        )
        .into();
        let root_key = model.root_key();
        let effective_key = if notification.treemap && notification.treemap_tile_hash != 0 {
            UiaNodeKey::new(
                UiaSurfaceNamespace::Treemap,
                notification.treemap_scope_hash,
                notification.treemap_tile_hash,
            )
        } else if notification.treemap {
            UiaNodeKey::new(
                UiaSurfaceNamespace::Treemap,
                notification.treemap_scope_hash,
                0,
            )
        } else {
            model.focus_key().unwrap_or(root_key)
        };
        let target = (effective_key != root_key)
            .then_some(effective_key)
            .filter(|k| model.resolve_node(*k).is_some())
            .and_then(|k| {
                make_provider_for_key(
                    k,
                    model.generation(),
                    Arc::clone(&model),
                    Arc::clone(&channel),
                    Arc::clone(&advised),
                )
                .cast::<IRawElementProviderSimple>()
                .ok()
            });
        let mut rid = effective_key.runtime_id_parts();
        raise_uia_notification(&root, target.as_ref(), Some(&mut rid), notification);
    });
}

#[allow(dead_code)]
fn _unused_uia_imports_check() {
    let _ = ExpandCollapseState_Expanded;
    let _ = UIA_ButtonControlTypeId;
    let _ = UIA_PaneControlTypeId;
    let _ = UIA_SelectionItemIsSelectedPropertyId;
}

#[cfg(test)]
mod tests {
    use super::*;
    use ff_ui_core::uia::{UiaColumnInfo, UiaColumnStatus, UiaItemInfo, UiaViewGeometry};

    struct MockBrowseSurface {
        geom: UiaViewGeometry,
        items: Vec<UiaItemInfo>,
    }

    impl UiaSurface for MockBrowseSurface {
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
                path: r"C:\Work".to_owned(),
                display_path: r"C:\Work".to_owned(),
                item_count: self.items.len(),
                status: UiaColumnStatus::Current,
                status_text: String::new(),
            }
        }

        fn uia_item_info_of(&self, _pane: usize, _col: usize, row: usize) -> UiaItemInfo {
            self.items[row].clone()
        }

        fn uia_focused_row(&self, _pane: usize, _column: usize) -> Option<usize> {
            Some(0)
        }
    }

    #[test]
    fn uia_providers_expose_items_marshal_mutations_and_reject_stale_handles() {
        let owner_state = Arc::new(UiaOwnerState::new());
        let snapshot = Arc::new(UiaTreeSnapshot::new(
            HWND::default(),
            Arc::clone(&owner_state),
            1.5,
        ));
        let surface = MockBrowseSurface {
            geom: UiaViewGeometry {
                dpi_scale: 1.5,
                keyboard_focus: true,
                ..Default::default()
            },
            items: vec![
                UiaItemInfo {
                    name: "alpha.txt".to_owned(),
                    full_path: r"C:\Work\alpha.txt".to_owned(),
                    volume_row_id: 1,
                    file_id_low: 100,
                    selected: true,
                    focused: true,
                    ..Default::default()
                },
                UiaItemInfo {
                    name: "beta".to_owned(),
                    is_directory: true,
                    full_path: r"C:\Work\beta".to_owned(),
                    volume_row_id: 1,
                    file_id_low: 101,
                    ..Default::default()
                },
            ],
        };
        snapshot.sync_from_uia_surface(&surface, RectF::new(0.0, 0.0, 800.0, 600.0));

        let channel = Arc::new(UiaMutationChannel::new(HWND::default(), 0x8001));
        let advised = Arc::new(UiaAdvisedEvents::new());
        let root_com: IRawElementProviderFragmentRoot =
            UiaRootProvider::new(snapshot.clone(), Arc::clone(&channel), Arc::clone(&advised))
                .into();

        // SAFETY: Exercising in-process COM UIA fragment methods on `root_com`.
        unsafe {
            let root_frag: IRawElementProviderFragment = root_com.cast().expect("fragment");
            let col_frag = root_frag
                .Navigate(NavigateDirection_FirstChild)
                .expect("column child");
            let first_item = col_frag
                .Navigate(NavigateDirection_FirstChild)
                .expect("first item");
            let first_simple: IRawElementProviderSimple = first_item.cast().expect("simple");
            let name_var = first_simple
                .GetPropertyValue(UIA_NamePropertyId)
                .expect("name property");
            assert_eq!(name_var.to_string(), "alpha.txt");

            let sel_item: ISelectionItemProvider = first_item.cast().expect("selection item");
            assert!(sel_item.IsSelected().expect("is selected").as_bool());

            let rid = first_item.GetRuntimeId().expect("runtime id");
            let parts = read_safearray_i32(rid);
            assert_eq!(parts.len(), 6);
            assert_eq!(parts[0], UiaAppendRuntimeId as i32);
            let _ = SafeArrayDestroy(rid);

            // Replace the tree with a different item so `first_item` becomes stale.
            let replacement = MockBrowseSurface {
                geom: surface.geom,
                items: vec![UiaItemInfo {
                    name: "gamma.txt".to_owned(),
                    full_path: r"C:\Work\gamma.txt".to_owned(),
                    volume_row_id: 1,
                    file_id_low: 200,
                    ..Default::default()
                }],
            };
            snapshot.sync_from_uia_surface(&replacement, RectF::new(0.0, 0.0, 800.0, 600.0));
            let stale_err = first_simple
                .GetPropertyValue(UIA_NamePropertyId)
                .expect_err("stale item must fail");
            assert_eq!(stale_err.code(), K_UIA_E_ELEMENTNOTAVAILABLE);

            // Retiring `owner_state` must invalidate the root provider as well.
            owner_state.retire();
            let root_simple: IRawElementProviderSimple = root_com.cast().expect("root simple");
            let retired_err = root_simple
                .GetPropertyValue(UIA_NamePropertyId)
                .expect_err("retired root must fail");
            assert_eq!(retired_err.code(), K_UIA_E_ELEMENTNOTAVAILABLE);
        }
    }

    #[test]
    fn hit_test_prefers_deepest_child_even_when_inserted_before_parent() {
        let owner_state = Arc::new(UiaOwnerState::new());
        let snapshot = Arc::new(UiaTreeSnapshot::new(
            HWND::default(),
            Arc::clone(&owner_state),
            1.0,
        ));
        let root_key = UiaNodeKey::root();
        let container_key = UiaNodeKey::new(UiaSurfaceNamespace::Home, 10, 0);
        let item_key = UiaNodeKey::new(UiaSurfaceNamespace::Home, 10, 200);
        let inner_btn_key = UiaNodeKey::new(UiaSurfaceNamespace::Home, 10, 201);

        // Insert leaf items *before* their parent container, mimicking `sync_from_uia_surface`.
        let root_desc = UiaNodeDescriptor {
            key: root_key,
            bounds_dip: RectF::new(0.0, 0.0, 1000.0, 800.0),
            children: vec![container_key],
            ..Default::default()
        };
        let item_desc = UiaNodeDescriptor {
            key: item_key,
            parent: Some(container_key),
            bounds_dip: RectF::new(20.0, 20.0, 300.0, 80.0),
            children: vec![inner_btn_key],
            ..Default::default()
        };
        let inner_btn_desc = UiaNodeDescriptor {
            key: inner_btn_key,
            parent: Some(item_key),
            bounds_dip: RectF::new(250.0, 30.0, 290.0, 70.0),
            ..Default::default()
        };
        let container_desc = UiaNodeDescriptor {
            key: container_key,
            parent: Some(root_key),
            bounds_dip: RectF::new(10.0, 10.0, 500.0, 400.0),
            children: vec![item_key],
            ..Default::default()
        };
        snapshot.replace_tree(
            1.0,
            root_desc,
            vec![item_desc, inner_btn_desc, container_desc],
            None,
        );

        assert_eq!(
            snapshot.node_from_client_dip(270.0, 50.0),
            Some(inner_btn_key)
        );
        assert_eq!(snapshot.node_from_client_dip(100.0, 50.0), Some(item_key));
        assert_eq!(
            snapshot.node_from_client_dip(400.0, 300.0),
            Some(container_key)
        );
        assert_eq!(snapshot.node_from_client_dip(800.0, 700.0), Some(root_key));

        // Verify `bind_uia_event_router` handles non-treemap StructureChanged with `focus_key == None`.
        let channel = Arc::new(UiaMutationChannel::new(HWND::default(), 0x8001));
        let advised = Arc::new(UiaAdvisedEvents::new());
        let mut router = UiaEventRouter::new();
        bind_uia_event_router(&mut router, snapshot, channel, advised);
        router.notify(&UiaEventNotification {
            kind: UiaEventKind::StructureChanged,
            ..Default::default()
        });
    }

    #[test]
    fn t1_t3_selection_only_update_linear_traversal_and_generation_staleness() {
        let owner_state = Arc::new(UiaOwnerState::new());
        let snapshot = Arc::new(UiaTreeSnapshot::new(
            HWND::default(),
            Arc::clone(&owner_state),
            1.0,
        ));
        let channel = Arc::new(UiaMutationChannel::new(HWND::default(), 0x8001));
        let advised = Arc::new(UiaAdvisedEvents::new());

        let root_key = UiaNodeKey::root();
        let scope = uia_hash_str("search:results");
        let list_key = UiaNodeKey::new(UiaSurfaceNamespace::Browse, scope, 0);
        let n = 100usize;
        let mut children = Vec::with_capacity(n);
        let mut extra = Vec::with_capacity(n + 1);
        for i in 0..n {
            let k = UiaNodeKey::new(UiaSurfaceNamespace::Browse, scope, (i as u64) + 1);
            children.push(k);
            extra.push(UiaNodeDescriptor {
                key: k,
                control_type: UIA_ListItemControlTypeId.0,
                name: format!("row_{i}"),
                is_offscreen: i >= 10,
                is_keyboard_focusable: true,
                has_keyboard_focus: i == 0,
                supports_selection_item: true,
                is_selected: i == 0,
                supports_invoke: true,
                supports_scroll_item: true,
                parent: Some(list_key),
                action_binding: UiaActionBinding::SearchItem {
                    pane: 0,
                    scope_hash: scope,
                    index: i,
                    identity: (i as u64) + 1,
                },
                ..Default::default()
            });
        }
        extra.push(UiaNodeDescriptor {
            key: list_key,
            control_type: UIA_ListControlTypeId.0,
            name: "Search Results".to_owned(),
            supports_selection: true,
            can_select_multiple: true,
            parent: Some(root_key),
            children: children.clone(),
            ..Default::default()
        });
        let root_desc = UiaNodeDescriptor {
            key: root_key,
            control_type: UIA_WindowControlTypeId.0,
            name: "FastFiles".to_owned(),
            children: vec![list_key],
            ..Default::default()
        };
        snapshot.replace_tree(1.0, root_desc.clone(), extra, Some(children[0]));

        let root_com: IRawElementProviderFragmentRoot = UiaRootProvider::new(
            Arc::clone(&snapshot) as Arc<dyn UiaProviderModel>,
            Arc::clone(&channel),
            Arc::clone(&advised),
        )
        .into();

        // SAFETY: Exercising in-process COM UIA provider methods on `root_com`.
        unsafe {
            let root_frag: IRawElementProviderFragment = root_com.cast().expect("frag");
            let list_frag = root_frag
                .Navigate(NavigateDirection_FirstChild)
                .expect("list");
            let first_row = list_frag
                .Navigate(NavigateDirection_FirstChild)
                .expect("row 0");
            let first_sel: ISelectionItemProvider = first_row.cast().expect("sel item");
            assert!(first_sel.IsSelected().expect("selected").as_bool());

            // Selection-only update must NOT rebuild tree or invalidate `first_row`!
            let before_metrics = snapshot.metrics();
            let gen_before = snapshot.generation();
            assert!(snapshot.update_selection_and_focus(
                list_key,
                &[children[50]],
                Some(children[50])
            ));
            let after_metrics = snapshot.metrics();
            assert_eq!(snapshot.generation(), gen_before);
            assert_eq!(after_metrics.tree_rebuilds, before_metrics.tree_rebuilds);
            assert_eq!(
                after_metrics.descriptor_builds,
                before_metrics.descriptor_builds
            );
            assert_eq!(
                after_metrics.selection_updates,
                before_metrics.selection_updates + 1
            );
            assert!(!first_sel.IsSelected().expect("row 0 deselected").as_bool());

            let focused = root_com.GetFocus().expect("GetFocus row 50");
            let focused_simple: IRawElementProviderSimple = focused.cast().expect("simple");
            assert_eq!(
                focused_simple
                    .GetPropertyValue(UIA_NamePropertyId)
                    .expect("name")
                    .to_string(),
                "row_50"
            );
            let has_kb = bool::try_from(
                &focused_simple
                    .GetPropertyValue(UIA_HasKeyboardFocusPropertyId)
                    .expect("has focus"),
            )
            .expect("bool variant");
            assert!(has_kb);

            // Bidirectional full traversal including offscreen items with ZERO child copies/comparisons.
            snapshot.reset_metrics();
            let mut cur = list_frag
                .Navigate(NavigateDirection_FirstChild)
                .expect("first");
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
            assert_eq!(fwd, n);
            assert_eq!(bwd, n);
            let walk_m = snapshot.metrics();
            assert_eq!(walk_m.child_id_copies, 0);
            assert_eq!(walk_m.sibling_comparisons, 0);
            assert_eq!(walk_m.descriptor_clones, 0);
            assert_eq!(walk_m.navigate_steps, (2 * n + 1) as u64);

            // Structural replacement invalidates old providers even if the same key is re-published!
            let replacement_extra = vec![
                UiaNodeDescriptor {
                    key: children[0],
                    control_type: UIA_ListItemControlTypeId.0,
                    name: "reused_key_replacement".to_owned(),
                    parent: Some(list_key),
                    supports_invoke: true,
                    ..Default::default()
                },
                UiaNodeDescriptor {
                    key: list_key,
                    control_type: UIA_ListControlTypeId.0,
                    name: "Search Results".to_owned(),
                    parent: Some(root_key),
                    children: vec![children[0]],
                    ..Default::default()
                },
            ];
            // Also pass a missing focus key -> focus must clear explicitly!
            snapshot.replace_tree(1.0, root_desc, replacement_extra, Some(children[99]));
            assert!(snapshot.focus_key().is_none());
            assert!(root_com.GetFocus().is_err());

            let stale_err = first_sel
                .IsSelected()
                .expect_err("old provider must be rejected after structural replacement");
            assert_eq!(stale_err.code(), K_UIA_E_ELEMENTNOTAVAILABLE);
        }
    }

    #[test]
    fn provider_survives_a_rebuild_only_while_it_stands_for_the_same_item() {
        let owner = Arc::new(UiaOwnerState::new());
        let snapshot = UiaTreeSnapshot::new(HWND::default(), owner, 1.0);
        let root_key = UiaNodeKey::root();
        let key = UiaNodeKey::new(UiaSurfaceNamespace::Home, uia_hash_str("recent.0"), 0);
        let publish = |path: &str, top: f32| {
            snapshot.replace_tree(
                1.0,
                UiaNodeDescriptor {
                    key: root_key,
                    children: vec![key],
                    ..Default::default()
                },
                vec![UiaNodeDescriptor {
                    key,
                    name: "notes.txt".to_owned(),
                    help_text: path.to_owned(),
                    bounds_dip: RectF::new(0.0, top, 10.0, top + 10.0),
                    supports_invoke: true,
                    parent: Some(root_key),
                    ..Default::default()
                }],
                None,
            );
            snapshot.generation()
        };
        let first = publish(r"C:\a\notes.txt", 0.0);
        // Moving or republishing the same item keeps it.
        publish(r"C:\a\notes.txt", 40.0);
        assert!(snapshot.is_same_since(key, first));
        // Another file with the same name in the same position does not.
        let second = publish(r"C:\b\notes.txt", 40.0);
        assert!(!snapshot.is_same_since(key, first));
        assert!(snapshot.is_same_since(key, second));
        // Coming back later is a new appearance.
        let third = publish(r"C:\a\notes.txt", 0.0);
        assert!(!snapshot.is_same_since(key, first));
        assert!(snapshot.is_same_since(key, third));
    }

    #[test]
    fn selection_of_an_older_list_contains_live_items() {
        let owner = Arc::new(UiaOwnerState::new());
        let snapshot = Arc::new(UiaTreeSnapshot::new(HWND::default(), owner, 1.0));
        let root_key = UiaNodeKey::root();
        let list_key = UiaNodeKey::new(UiaSurfaceNamespace::Browse, 7, 0);
        let publish = |item: u64| {
            let item_key = UiaNodeKey::new(UiaSurfaceNamespace::Browse, 7, item);
            snapshot.replace_tree(
                1.0,
                UiaNodeDescriptor {
                    key: root_key,
                    children: vec![list_key],
                    ..Default::default()
                },
                vec![
                    UiaNodeDescriptor {
                        key: item_key,
                        name: format!("file {item}"),
                        supports_selection_item: true,
                        is_selected: true,
                        parent: Some(list_key),
                        ..Default::default()
                    },
                    UiaNodeDescriptor {
                        key: list_key,
                        name: "Files".to_owned(),
                        supports_selection: true,
                        parent: Some(root_key),
                        children: vec![item_key],
                        ..Default::default()
                    },
                ],
                None,
            );
        };
        publish(1);
        let root_com: IRawElementProviderFragmentRoot = UiaRootProvider::new(
            Arc::clone(&snapshot) as Arc<dyn UiaProviderModel>,
            Arc::new(UiaMutationChannel::new(HWND::default(), 0x8001)),
            Arc::new(UiaAdvisedEvents::new()),
        )
        .into();
        // SAFETY: In-process COM calls on live providers. The returned array holds one
        // `IUnknown`, read with its own reference before the array is destroyed.
        unsafe {
            let root: IRawElementProviderFragment = root_com.cast().unwrap();
            let list: ISelectionProvider = root
                .Navigate(NavigateDirection_FirstChild)
                .unwrap()
                .cast()
                .unwrap();
            // The folder shows another file now; the list itself is still the same element.
            publish(2);
            let array = list.GetSelection().unwrap();
            let mut item: Option<windows::core::IUnknown> = None;
            windows::Win32::System::Ole::SafeArrayGetElement(array, &0i32, (&raw mut item).cast())
                .unwrap();
            let _ = SafeArrayDestroy(array);
            let item: IRawElementProviderSimple = item.unwrap().cast().unwrap();
            assert_eq!(
                item.GetPropertyValue(UIA_NamePropertyId)
                    .expect("the selected item is available")
                    .to_string(),
                "file 2"
            );
        }
    }
}
