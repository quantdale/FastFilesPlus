//! Black-box acceptance and regression tests for `ff-ui-core`.
//!
//! Ports all scenarios from `UiSeamsTests.cpp` across the headless `ffui` seams
//! (using a mock `WindowProbe`), plus `StorageTree` 3-pass O(N) rollups & top-K heaps,
//! `CushionTreemap` Bruls squarified layout + van Wijk BGRA8 rasterizer + 64x64 CSR
//! hit-test + `CategoryEngine`, `FileOperationPolicy` + `OperationHistory` +
//! `BatchRename` 2-phase staging & swap-safe rollback, `CommandRegistry` (all
//! baseline commands + `ShortcutMap` dup/conflict rejection), and `Preview` pure
//! decoders/sniffers.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ff_protocol::snapshot_format::{
    DirectoryEnumerationStatus, SnapshotDirectory, SnapshotDirectoryEntry,
};
use ff_ui_core::commands::{
    CommandContext, CommandRegistry, KeyChord, KeyModifiers, RebindResult, SelectionApplicability,
    SelectionItem, SelectionKind, ShortcutMap, ShortcutScope, classify_selection, command_enabled,
    command_uses_selection, format_key_chord, is_shortcut_dispatch_allowed,
    register_baseline_commands, search_commands, vk,
};
use ff_ui_core::file_ops::{
    BatchRenameCase, BatchRenameEntry, BatchRenameOptions, ConflictChoice, ConflictDecision,
    OperationHistory, ReplacementSafety, ReplacementTarget, ReversibleOperation,
    ReversibleOperationKind, ReversiblePath, UndoRedoReconciler, build_link_plan,
    build_phase2_rollback_steps, build_restore_plan, build_transfer_plan,
    compute_batch_rename_plan, evaluate_replacement_safety, generate_keep_both_name,
    is_requested_cancellation_failure, is_valid_file_name, plan_two_phase_batch_rename,
    transfer_paths_overlap,
};
use ff_ui_core::preview::{
    FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
    K_DEFAULT_TEXT_PREVIEW_BYTES, K_MAX_TEXT_PREVIEW_BYTES, K_TEXT_PREVIEW_LINE_CEILING,
    PreviewKind, PreviewState, apply_exif_dimensions, compute_letterbox_rect, decode_text_preview,
    exif_transform_for_orientation, is_archive_preview_extension, is_cloud_placeholder_attributes,
    is_image_preview_extension, is_known_binary_extension, is_shell_thumbnail_preview_extension,
    is_text_extension_match, parse_zip_preview_from_bytes, preview_selection_equivalent,
    resolve_preview_state_presentation, scale_preview_dimensions, sniff_text_content,
    text_preview_byte_budget, validate_image_preview_dimensions,
};
use ff_ui_core::seams::address_bar_focus::address_edit_closed_focus_target;
use ff_ui_core::seams::async_result_gate::{AsyncResultGate, AsyncResultToken};
use ff_ui_core::seams::async_work_admission::{AsyncTaskHandle, admit_async_work};
use ff_ui_core::seams::chrome_layout::{
    ChromeWidthClass, classify_chrome_width, compute_chrome_layout, compute_chrome_location_row,
};
use ff_ui_core::seams::chrome_tab_traversal::{
    ChromeTabTarget, append_chrome_tab_stop, next_chrome_tab_target,
};
use ff_ui_core::seams::column_visibility::column_reveal_scroll_offset;
use ff_ui_core::seams::details_aggregate_state::{FolderAggregateKey, FolderAggregateRequestState};
use ff_ui_core::seams::details_layout::{DetailsPresentation, compute_details_layout};
use ff_ui_core::seams::dialog_focus_return::dialog_closed_focus_target;
use ff_ui_core::seams::display_path::{
    display_path_leaf_with_resolver, normalize_display_path_with_resolver,
    normalize_path_derived_display_label, strip_display_path_prefix,
};
use ff_ui_core::seams::drop_feedback_layout::{
    DropFeedbackInput, DropFeedbackKind, compute_drop_feedback_geometry,
};
use ff_ui_core::seams::gui_show_command::{SW_HIDE, SW_SHOWNORMAL, normalize_gui_show_command};
use ff_ui_core::seams::home_layout::{
    HomeLayoutInput, HomeSectionKind, compute_home_layout, home_section_item_height,
};
use ff_ui_core::seams::icon_lru::IconLru;
use ff_ui_core::seams::native_overlay_layout::should_preserve_overlay_z_order;
use ff_ui_core::seams::palette_focus::probe_palette_focus_ready;
use ff_ui_core::seams::responsive_layout::{UiResponsiveState, classify_content_width};
use ff_ui_core::seams::search_filters_disclosure::{
    K_SEARCH_FILTERS_AUTOMATION_ID, K_SEARCH_FILTERS_CONTROL_ID, SearchFiltersDisclosureState,
    search_button_automation_id, to_search_filters_disclosure_state,
};
use ff_ui_core::seams::search_layout::compute_search_surface_layout;
use ff_ui_core::seams::search_result_metadata::search_allocated_size_text;
use ff_ui_core::seams::search_row_layout::compute_search_context_layout;
use ff_ui_core::seams::search_snapshot_refresh::{
    SearchSnapshotRefreshAction, decide_search_snapshot_refresh,
};
use ff_ui_core::seams::search_tab_order::{SearchFocusTarget, next_search_focus_target};
use ff_ui_core::seams::selection_diagnostics::{
    K_SELECTION_DIAGNOSTICS_QUERY, K_SELECTION_DIAGNOSTICS_RESPONSE,
};
use ff_ui_core::seams::selection_identity::{
    SelectionIndexState, capture_selection_identity_state, make_selection_identity,
    restore_selection_index_state,
};
use ff_ui_core::seams::settings_pages::{SettingsPageControls, settings_control_on_page};
use ff_ui_core::seams::shell_layout::{ShellLayoutRect, compute_main_shell_layout};
use ff_ui_core::seams::sidebar_destinations::{
    SidebarDestinationInput, SidebarDestinationKind, build_sidebar_destinations,
    sidebar_destination_is_filesystem, sidebar_destination_is_tool,
    sidebar_destination_treat_as_unavailable,
};
use ff_ui_core::seams::snapshot_aggregate::{
    K_SNAPSHOT_FILE_ATTRIBUTE_REPARSE_POINT, aggregate_snapshot_directory,
};
use ff_ui_core::seams::snapshot_freshness::{
    SnapshotFailureReason, SnapshotFreshness, SnapshotViewState,
};
use ff_ui_core::seams::snapshot_path_lookup::find_snapshot_directory;
use ff_ui_core::seams::storage_layout::{compute_storage_surface_layout, storage_status_rect};
use ff_ui_core::seams::storage_percentage::{
    compute_storage_percentage, storage_percentage_nearly_equal,
};
use ff_ui_core::seams::storage_radio_state::{
    StorageRadioVisualState, resolve_storage_radio_visual_state, storage_mode_has_tab_stop,
    storage_mode_radio_style, storage_push_button_style,
};
use ff_ui_core::seams::storage_ranking::{
    normalize_storage_ranking_scope, storage_ranking_contains, storage_ranking_location_text,
};
use ff_ui_core::seams::storage_visibility::{
    StorageControl, StorageViewMode, storage_control_visible, storage_coverage_text,
    storage_items_status_text, storage_not_indexed_status_text, storage_overview_status_text,
    storage_rows_are_files, storage_treemap_status_text, storage_unavailable_status_text,
    storage_unavailable_volume_status_text, storage_waiting_status_text,
};
use ff_ui_core::seams::treemap_layout::{TreemapNode, hit_test_client_point, layout_treemap};
use ff_ui_core::seams::treemap_semantics::{TreemapVolumeInfo, build_treemap_item_metadata};
use ff_ui_core::seams::uia_events::{UiaEventKind, UiaEventNotification, UiaEventRouter};
use ff_ui_core::seams::uia_identity::uia_item_identity_hash;
use ff_ui_core::seams::uia_lifetime::UiaOwnerState;
use ff_ui_core::seams::uia_surface::{UiaSearchResultInfo, semantic_list_item_identity};
use ff_ui_core::seams::{WindowId, WindowProbe};
use ff_ui_core::storage::{
    CategoryEngine, CushionTreemap, K_STORAGE_CATEGORY_DOCUMENTS, K_STORAGE_CATEGORY_VIDEOS,
    K_STORAGE_FLAG_ALLOCATED_KNOWN, K_STORAGE_FLAG_DIR, StorageNode, StorageTree,
    TreemapLayoutOptions,
};
use ff_ui_core::ui_theme::RectF;

struct MockWindowProbe {
    states: HashMap<usize, (bool, bool)>,
}

impl WindowProbe for MockWindowProbe {
    fn is_valid(&self, id: WindowId) -> bool {
        self.states.contains_key(&id.0)
    }

    fn is_visible(&self, id: WindowId) -> bool {
        self.states.get(&id.0).is_some_and(|&(v, _)| v)
    }

    fn is_enabled(&self, id: WindowId) -> bool {
        self.states.get(&id.0).is_some_and(|&(_, e)| e)
    }
}

struct MockAsyncTask(bool);

impl AsyncTaskHandle for MockAsyncTask {
    fn is_finished(&self) -> bool {
        self.0
    }
}

// ---------------------------------------------------------------------------
// 1. UiSeamsTests.cpp full port + all 42+ headless seams
// ---------------------------------------------------------------------------

#[test]
fn ui_seams_async_gate_work_admission_and_icon_lru() {
    let mut gate = AsyncResultGate::new();
    assert!(!gate.accept(AsyncResultToken::default()));

    let tok1 = gate.begin(10);
    assert!(gate.accept(tok1));
    let tok2 = gate.begin(10);
    assert!(!gate.accept(tok1));
    assert!(gate.accept(tok2));
    let tok3 = gate.invalidate(11);
    assert!(!gate.accept(tok2));
    assert!(gate.accept(tok3));

    let mut work = vec![MockAsyncTask(false), MockAsyncTask(false)];
    assert!(!admit_async_work(&mut work, 2));
    work[0].0 = true;
    assert!(admit_async_work(&mut work, 2));
    assert_eq!(work.len(), 1);
    work[0].0 = true;
    assert!(admit_async_work(&mut work, 1));
    assert!(work.is_empty());

    let mut lru = IconLru::new();
    lru.touch("a.ico");
    lru.touch("b.ico");
    lru.touch("c.ico");
    lru.touch("a.ico");
    let evicted = lru.trim_to(2);
    assert_eq!(evicted, vec!["b.ico".to_owned()]);
    assert_eq!(lru.len(), 2);
    lru.clear();
    assert!(lru.is_empty());
}

#[test]
fn ui_seams_snapshot_freshness_lookup_reparse_safe_aggregate_and_selection() {
    let mut f = SnapshotFreshness::new();
    assert_eq!(f.state, SnapshotViewState::Loading);
    assert!(!f.accept_generation(0));

    f.announce_generation(2);
    assert!(!f.accept_generation(1));
    assert!(f.accept_generation(2));
    assert_eq!(f.state, SnapshotViewState::Current);
    assert!(f.has_last_known_good());

    assert!(f.fail(SnapshotFailureReason::Disconnected, 3));
    assert_eq!(f.state, SnapshotViewState::StaleWithError);
    assert!(!f.accept_generation(2));
    assert!(f.accept_generation(3));
    assert_eq!(f.state, SnapshotViewState::Current);

    assert!(f.force_unavailable(SnapshotFailureReason::NoLongerAvailable, 4));
    assert_eq!(f.state, SnapshotViewState::Unavailable);

    f.reset_for_new_source();
    assert!(f.accept_generation(1));
    assert_eq!(f.state, SnapshotViewState::Current);

    // Reparse-safe directory snapshot aggregate
    let mut snap = BTreeMap::new();
    snap.insert(
        r"C:\Root".to_owned(),
        SnapshotDirectory {
            status: DirectoryEnumerationStatus::Success,
            entries: vec![
                SnapshotDirectoryEntry {
                    name: "a.bin".encode_utf16().collect(),
                    size_bytes: 100,
                    allocated_size_bytes: 4096,
                    allocated_size_known: true,
                    ..Default::default()
                },
                SnapshotDirectoryEntry {
                    name: "Sub".encode_utf16().collect(),
                    is_directory: true,
                    allocated_size_known: true,
                    ..Default::default()
                },
                SnapshotDirectoryEntry {
                    name: "LinkToRoot".encode_utf16().collect(),
                    is_directory: true,
                    attributes: K_SNAPSHOT_FILE_ATTRIBUTE_REPARSE_POINT,
                    allocated_size_known: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
    );
    snap.insert(
        r"C:\Root\Sub".to_owned(),
        SnapshotDirectory {
            status: DirectoryEnumerationStatus::Success,
            entries: vec![SnapshotDirectoryEntry {
                name: "b.bin".encode_utf16().collect(),
                size_bytes: 250,
                allocated_size_known: false,
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    snap.insert(
        r"C:\Root\LinkToRoot".to_owned(),
        SnapshotDirectory {
            status: DirectoryEnumerationStatus::Success,
            entries: vec![SnapshotDirectoryEntry {
                name: "should_not_count.bin".encode_utf16().collect(),
                size_bytes: 99_999,
                ..Default::default()
            }],
            ..Default::default()
        },
    );

    assert!(find_snapshot_directory(&snap, r"c:\root").is_some());
    let agg = aggregate_snapshot_directory(&snap, r"C:\Root");
    assert!(agg.complete);
    assert!(!agg.allocated_complete);
    assert_eq!(agg.item_count, 4);
    assert_eq!(agg.total_size_bytes, 350);
    assert_eq!(agg.total_allocated_size_bytes, 4096);
    assert_eq!(agg.allocated_bytes_known_count, 3);
    assert_eq!(agg.allocated_bytes_total_count, 4);

    // Selection identity preserves FRN across rename and refuses indexed->degraded downgrade.
    let before = vec![
        make_selection_identity(r"C:\Dir", "old_name.txt", 1, 500, 0),
        make_selection_identity(r"C:\Dir", "degraded.txt", 0, 0, 0),
    ];
    let mut sel = BTreeSet::new();
    sel.insert(0);
    sel.insert(1);
    let captured = capture_selection_identity_state(
        &before,
        &SelectionIndexState {
            selected_indices: sel,
            selection_anchor: Some(0),
            focus_index: Some(1),
        },
    );
    let after = vec![
        make_selection_identity(r"C:\Dir", "degraded.txt", 1, 999, 0),
        make_selection_identity(r"C:\Dir", "new_name.txt", 1, 500, 0),
    ];
    let restored = restore_selection_index_state(&after, &captured);
    assert_eq!(restored.selected_indices.len(), 1);
    assert!(restored.selected_indices.contains(&1));
    assert_eq!(restored.selection_anchor, Some(1));
    assert_eq!(restored.focus_index, None);
}

#[test]
fn ui_seams_treemap_layout_semantics_storage_ranking_percentage_and_uia() {
    let mut nodes = vec![
        TreemapNode {
            name: "BigA".to_owned(),
            path: r"C:\Root\BigA".to_owned(),
            size_bytes: 60_000,
            total_size_bytes: 60_000,
            allocated_size_bytes: 60_000,
            allocated_size_known: true,
            ..Default::default()
        },
        TreemapNode {
            name: "BigB".to_owned(),
            path: r"C:\Root\BigB".to_owned(),
            size_bytes: 30_000,
            total_size_bytes: 30_000,
            allocated_size_bytes: 30_000,
            allocated_size_known: true,
            ..Default::default()
        },
        TreemapNode {
            name: "Tiny1".to_owned(),
            path: r"C:\Root\Tiny1".to_owned(),
            size_bytes: 10,
            total_size_bytes: 10,
            allocated_size_bytes: 10,
            allocated_size_known: true,
            ..Default::default()
        },
        TreemapNode {
            name: "Tiny2".to_owned(),
            path: r"C:\Root\Tiny2".to_owned(),
            size_bytes: 20,
            total_size_bytes: 20,
            allocated_size_bytes: 20,
            allocated_size_known: true,
            ..Default::default()
        },
        TreemapNode {
            name: "Tiny3".to_owned(),
            path: r"C:\Root\Tiny3".to_owned(),
            size_bytes: 5,
            total_size_bytes: 5,
            allocated_size_bytes: 5,
            allocated_size_known: true,
            ..Default::default()
        },
        TreemapNode {
            name: "PendingDir".to_owned(),
            path: r"C:\Root\PendingDir".to_owned(),
            is_directory: true,
            calculating: true,
            ..Default::default()
        },
    ];
    let raw: Vec<usize> = (0..nodes.len()).collect();
    let mut rects = Vec::new();
    layout_treemap(
        &mut nodes, &mut rects, 0.0, 0.0, 100.0, 100.0, &raw, 0, true,
    );

    assert_eq!(nodes.len(), 7);
    assert!(nodes[6].synthetic);
    assert_eq!(nodes[6].aggregate_item_count, 3);
    assert_eq!(nodes[6].total_size_bytes, 35);
    assert_eq!(rects.len(), 4);

    const EPS: f32 = 1e-3;
    for (i, r) in rects.iter().enumerate() {
        assert!(r.x.is_finite() && r.y.is_finite() && r.width.is_finite() && r.height.is_finite());
        assert!(r.width >= 0.0 && r.height >= 0.0);
        assert!(r.x >= -EPS && r.y >= -EPS);
        assert!(r.x + r.width <= 100.0 + EPS && r.y + r.height <= 100.0 + EPS);
        for o in &rects[i + 1..] {
            let disjoint = (r.x + r.width <= o.x + EPS)
                || (o.x + o.width <= r.x + EPS)
                || (r.y + r.height <= o.y + EPS)
                || (o.y + o.height <= r.y + EPS);
            assert!(disjoint);
        }
    }

    let first = rects[0];
    let norm_x = first.x + first.width * 0.5;
    let norm_y = first.y + first.height * 0.5;
    let client_x = 240.0 + norm_x * (800.0 / 100.0);
    let client_y = 48.0 + norm_y * (600.0 / 100.0);
    assert_eq!(
        hit_test_client_point(&rects, client_x, client_y, 240.0, 48.0, 800.0, 600.0),
        Some(first.node_idx)
    );

    let meta = build_treemap_item_metadata(
        &nodes[first.node_idx],
        90_035,
        true,
        &TreemapVolumeInfo {
            used_bytes: 180_070,
            known: true,
        },
        r"C:\Root",
        1,
        42,
        first.x,
        first.y,
        first.width,
        first.height,
        false,
    );
    assert!(meta.invokable);
    assert!(meta.full_description.contains("BigA"));

    // Storage ranking, percentage, UIA identity/lifetime/events/surface
    let drive_scope = normalize_storage_ranking_scope(r"\\?\C:\Work\Proj\").unwrap();
    assert_eq!(drive_scope.match_path, r"C:\Work\Proj");
    assert!(drive_scope.indexed_supported);
    let unc_scope = normalize_storage_ranking_scope(r"\\?\UNC\Srv\Share\Dir").unwrap();
    assert_eq!(unc_scope.match_path, r"\\Srv\Share\Dir");
    assert!(!unc_scope.indexed_supported);
    assert!(normalize_storage_ranking_scope(r"C:\Work\..\Windows").is_none());
    assert!(normalize_storage_ranking_scope(r"relative\path").is_none());
    assert!(normalize_storage_ranking_scope(r"\\SrvOnly").is_none());

    assert!(storage_ranking_contains(&drive_scope, r"c:\work\proj\sub"));
    assert!(!storage_ranking_contains(
        &drive_scope,
        r"C:\Work\Proj2\sub"
    ));
    assert_eq!(
        storage_ranking_location_text(r"C:\Work\Proj", r"C:\Work\Proj"),
        "This folder"
    );
    assert_eq!(
        storage_ranking_location_text(r"C:\Work\Proj", r"C:\Work\Proj\Sub\Deep"),
        r"Sub\Deep"
    );

    let zero_known = compute_storage_percentage(0, 1000, true);
    assert!(zero_known.known);
    assert_eq!(zero_known.display, "0.0%");
    assert!(!compute_storage_percentage(100, 1000, false).known);
    assert!(!compute_storage_percentage(100, 0, true).known);
    let huge = compute_storage_percentage(u64::MAX, u64::MAX, true);
    assert!(huge.known);
    assert!(storage_percentage_nearly_equal(huge.sort_key, 1.0));

    let frn1 = uia_item_identity_hash(1, 42, 0, r"C:\Old.txt");
    let frn2 = uia_item_identity_hash(1, 42, 0, r"C:\Renamed.txt");
    assert_eq!(frn1, frn2);
    assert_ne!(
        uia_item_identity_hash(0, 0, 0, r"C:\A.txt"),
        uia_item_identity_hash(0, 0, 0, r"C:\B.txt")
    );

    let info_a = UiaSearchResultInfo {
        name: "Old.txt".to_owned(),
        folder: r"C:\".to_owned(),
        volume_id: 1,
        id: 42,
        full_path: r"C:\Old.txt".to_owned(),
        ..Default::default()
    };
    let info_b = UiaSearchResultInfo {
        name: "Renamed.txt".to_owned(),
        full_path: r"C:\Renamed.txt".to_owned(),
        ..info_a.clone()
    };
    assert_eq!(
        semantic_list_item_identity(&info_a),
        semantic_list_item_identity(&info_b)
    );

    let owner = UiaOwnerState::new();
    assert!(owner.is_alive());
    owner.retire();
    assert!(!owner.is_alive());

    let mut router = UiaEventRouter::new();
    router.notify(&UiaEventNotification::default());
    let delivered = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&delivered);
    router.set(move |n| {
        if n.kind == UiaEventKind::Invoked {
            counter.fetch_add(1, Ordering::Relaxed);
        }
    });
    router.notify(&UiaEventNotification {
        kind: UiaEventKind::Invoked,
        ..Default::default()
    });
    assert_eq!(delivered.load(Ordering::Relaxed), 1);
    router.clear();
    router.notify(&UiaEventNotification {
        kind: UiaEventKind::Invoked,
        ..Default::default()
    });
    assert_eq!(delivered.load(Ordering::Relaxed), 1);
}

#[test]
fn ui_seams_window_probe_focus_layout_and_navigation_contracts() {
    let mut states = HashMap::new();
    states.insert(1, (true, true)); // owner
    states.insert(2, (true, true)); // chrome
    states.insert(3, (true, true)); // ctrl 1
    states.insert(4, (false, true)); // hidden ctrl
    states.insert(5, (true, false)); // disabled ctrl
    states.insert(6, (true, true)); // ctrl 2
    let probe = MockWindowProbe { states };

    assert_eq!(
        address_edit_closed_focus_target(&probe, WindowId(1), WindowId(2)),
        WindowId(1)
    );
    assert_eq!(
        address_edit_closed_focus_target(&probe, WindowId(99), WindowId(2)),
        WindowId(2)
    );
    assert_eq!(
        dialog_closed_focus_target(&probe, WindowId(1), WindowId(2)),
        Some(WindowId(1))
    );
    assert_eq!(
        dialog_closed_focus_target(&probe, WindowId(99), WindowId(2)),
        None
    );

    let mut stops = Vec::new();
    append_chrome_tab_stop(&probe, &mut stops, WindowId(3));
    append_chrome_tab_stop(&probe, &mut stops, WindowId(4));
    append_chrome_tab_stop(&probe, &mut stops, WindowId(5));
    append_chrome_tab_stop(&probe, &mut stops, WindowId(6));
    assert_eq!(stops, vec![WindowId(3), WindowId(6)]);
    assert_eq!(
        next_chrome_tab_target(&probe, &stops, WindowId(6), WindowId(1), false),
        ChromeTabTarget {
            target: WindowId(1),
            consume: true
        }
    );
    assert_eq!(
        next_chrome_tab_target(&probe, &stops, WindowId(3), WindowId(1), true),
        ChromeTabTarget {
            target: WindowId(1),
            consume: true
        }
    );

    assert!(probe_palette_focus_ready(&probe, WindowId(3), WindowId(3)));
    assert!(!probe_palette_focus_ready(&probe, WindowId(4), WindowId(4)));
    assert!(!probe_palette_focus_ready(&probe, WindowId(5), WindowId(5)));
    assert!(should_preserve_overlay_z_order(&probe, WindowId(3)));
    assert!(!should_preserve_overlay_z_order(&probe, WindowId(4)));
    assert_eq!(normalize_gui_show_command(SW_HIDE), SW_SHOWNORMAL);

    assert_eq!(
        next_search_focus_target(SearchFocusTarget::QueryEdit, false),
        SearchFocusTarget::FiltersToggle
    );
    assert_eq!(
        next_search_focus_target(SearchFocusTarget::FiltersToggle, false),
        SearchFocusTarget::ResultList
    );
    assert_eq!(
        next_search_focus_target(SearchFocusTarget::FiltersToggle, true),
        SearchFocusTarget::ScopeCombo
    );
    assert!(settings_control_on_page(SettingsPageControls::RULE_LIST, 3));
    assert!(!settings_control_on_page(
        SettingsPageControls::RULE_LIST,
        0
    ));

    // Remaining layout, display, search, shell, sidebar & storage seams
    assert_eq!(classify_chrome_width(600.0), ChromeWidthClass::Narrow);
    assert_eq!(classify_chrome_width(900.0), ChromeWidthClass::Normal);
    assert_eq!(classify_chrome_width(1300.0), ChromeWidthClass::Wide);
    let chrome_fit = compute_chrome_layout(1280.0, 4, 1);
    assert!(!chrome_fit.tabs.overflow);
    let chrome = compute_chrome_layout(1280.0, 15, 7);
    assert!(chrome.tabs.overflow);
    assert!(chrome.show_toolbar_actions);
    let loc_row = compute_chrome_location_row(&chrome, 80.0);
    assert!(loc_row.has_error);

    assert_eq!(
        column_reveal_scroll_offset(2, 220.0, 880.0, 400.0, 0.0),
        260.0
    );

    let mut agg_state = FolderAggregateRequestState::default();
    let agg_key = FolderAggregateKey {
        volume_row_id: 1,
        file_id_low: 42,
        file_id_high: 0,
    };
    assert!(agg_state.needs_request(&agg_key));
    agg_state.begin(agg_key);
    agg_state.set_request_id(77);
    assert!(!agg_state.needs_request(&agg_key));
    assert!(agg_state.accepts(77));
    assert!(!agg_state.accepts(78));
    agg_state.invalidate();
    assert!(!agg_state.accepts(77));

    let det_full = compute_details_layout(1400.0, 800.0, true, 1.0, false);
    assert_eq!(det_full.presentation, DetailsPresentation::Full);
    let det_rail = compute_details_layout(500.0, 800.0, true, 1.0, false);
    assert_eq!(det_rail.presentation, DetailsPresentation::DisclosureRail);

    assert_eq!(
        strip_display_path_prefix(r"\\?\UNC\Srv\Share"),
        r"\\Srv\Share"
    );
    assert_eq!(
        normalize_display_path_with_resolver(r"\\?\C:\PROGRA~1\Fast", |_| {
            r"\\?\C:\Program Files\Fast".to_owned()
        }),
        r"C:\Program Files\Fast"
    );
    assert_eq!(
        display_path_leaf_with_resolver(r"C:\PROGRA~1\Fast", |_| r"C:\Program Files\Fast"
            .to_owned()),
        "Fast"
    );
    assert_eq!(
        normalize_path_derived_display_label("Fast", r"C:\PROGRA~1\Fast", |_| {
            r"C:\Program Files\Fast".to_owned()
        }),
        "Fast"
    );

    let shell = compute_main_shell_layout(1440.0, 900.0, 220.0, 72.0, true, 1.0, true);
    let drop_dual = compute_drop_feedback_geometry(&DropFeedbackInput {
        shell_layout: shell,
        drop_x_dip: 100.0,
        active_pane_count: 2,
        active: true,
        valid: true,
    });
    assert_eq!(drop_dual.kind, DropFeedbackKind::PaneSplitStrip);
    let drop_single = compute_drop_feedback_geometry(&DropFeedbackInput {
        shell_layout: shell,
        drop_x_dip: 100.0,
        active_pane_count: 1,
        active: true,
        valid: true,
    });
    assert_eq!(drop_single.kind, DropFeedbackKind::ViewportOutline);

    let home = compute_home_layout(&HomeLayoutInput {
        viewport_width: 1200.0,
        viewport_height: 800.0,
        pinned_count: 3,
        recent_folder_count: 4,
        recent_search_count: 2,
        known_folder_count: 3,
        show_actions: true,
    });
    assert_eq!(home.column_count, 2);
    assert_eq!(home_section_item_height(HomeSectionKind::Pinned, 2), 56.0);

    assert_eq!(
        classify_content_width(500.0, false),
        UiResponsiveState::Narrow
    );
    assert_eq!(
        classify_content_width(1100.0, false),
        UiResponsiveState::Wide
    );
    assert_eq!(
        to_search_filters_disclosure_state(true),
        SearchFiltersDisclosureState::Expanded
    );
    assert_eq!(
        search_button_automation_id(K_SEARCH_FILTERS_CONTROL_ID),
        Some(K_SEARCH_FILTERS_AUTOMATION_ID)
    );
    let search_surf = compute_search_surface_layout(&ShellLayoutRect::new(0.0, 0.0, 800.0, 600.0));
    assert!(!search_surf.compact);
    assert_eq!(
        search_allocated_size_text(0, false, |_| "0 B".to_owned()),
        "Size on disk unknown"
    );
    assert_eq!(
        search_allocated_size_text(4096, true, |b| format!("{b} B")),
        "4096 B on disk"
    );
    let row_ctx = compute_search_context_layout(40, 640, 12, 8, 120);
    assert!(row_ctx.location_right < row_ctx.metadata_left);

    assert_eq!(
        decide_search_snapshot_refresh(true, true, 500).action,
        SearchSnapshotRefreshAction::Defer
    );
    assert_eq!(
        decide_search_snapshot_refresh(true, true, 2000).action,
        SearchSnapshotRefreshAction::DispatchNow
    );
    assert_ne!(
        K_SELECTION_DIAGNOSTICS_QUERY,
        K_SELECTION_DIAGNOSTICS_RESPONSE
    );

    let sidebar = build_sidebar_destinations(&SidebarDestinationInput {
        drives: vec![(r"C:\".to_owned(), "Local Disk (C:)".to_owned())],
        known_folders: vec![(String::new(), "Unavailable".to_owned())],
        bookmarks: vec![(r"C:\Work".to_owned(), "Work".to_owned())],
        ..Default::default()
    });
    assert!(sidebar_destination_is_tool(SidebarDestinationKind::Home));
    assert!(sidebar_destination_is_filesystem(
        SidebarDestinationKind::Drive
    ));
    assert!(sidebar.iter().any(sidebar_destination_treat_as_unavailable));

    let st_surf = compute_storage_surface_layout(&ShellLayoutRect::new(0.0, 0.0, 1200.0, 800.0));
    assert!(!st_surf.compact_modes);
    assert_eq!(
        storage_status_rect(&st_surf, true).left,
        st_surf.category_filter.left
    );
    assert_ne!(storage_push_button_style(), 0);
    assert!(storage_mode_has_tab_stop(0));
    assert!(!storage_mode_has_tab_stop(1));
    assert_ne!(storage_mode_radio_style(0), storage_mode_radio_style(1));
    assert_eq!(
        resolve_storage_radio_visual_state(true, false, true, false),
        StorageRadioVisualState::CheckedFocused
    );
    assert!(storage_rows_are_files(StorageViewMode::LargestFiles));
    assert!(!storage_rows_are_files(StorageViewMode::ByCategory));
    assert!(storage_control_visible(
        StorageViewMode::Treemap,
        StorageControl::TreemapSurface
    ));
    assert!(!storage_overview_status_text(2, true).is_empty());
    assert!(!storage_items_status_text(5, false).is_empty());
    assert!(!storage_treemap_status_text().is_empty());
    assert!(!storage_coverage_text(false).is_empty());
    assert!(!storage_waiting_status_text(true).is_empty());
    assert!(!storage_not_indexed_status_text(true).is_empty());
    assert!(!storage_unavailable_status_text(true).is_empty());
    assert!(!storage_unavailable_volume_status_text().is_empty());
}

// ---------------------------------------------------------------------------
// 2. StorageTree 3-pass O(N) rollups, parent_idx repair, CushionTreemap & CategoryEngine
// ---------------------------------------------------------------------------

#[test]
fn storage_tree_rollups_treemap_rasterizer_csr_hit_test_and_category_engine() {
    let mut tree = StorageTree::new();
    tree.root_path = r"C:\Test".to_owned();
    let (r_off, r_len) = tree.append_name("Test");
    tree.nodes.push(StorageNode {
        parent_idx: u32::MAX,
        first_child_idx: 1,
        child_count: 2,
        name_offset: r_off,
        name_len: r_len,
        flags: K_STORAGE_FLAG_DIR,
        ..Default::default()
    });

    let (d1_off, d1_len) = tree.append_name("SmallDir");
    let (d2_off, d2_len) = tree.append_name("BigDir");
    tree.nodes.push(StorageNode {
        parent_idx: 0,
        first_child_idx: 3,
        child_count: 1,
        name_offset: d1_off,
        name_len: d1_len,
        flags: K_STORAGE_FLAG_DIR,
        ..Default::default()
    });
    tree.nodes.push(StorageNode {
        parent_idx: 0,
        first_child_idx: 4,
        child_count: 1,
        name_offset: d2_off,
        name_len: d2_len,
        flags: K_STORAGE_FLAG_DIR,
        ..Default::default()
    });

    let ext_mp4 = tree.intern_extension(".mp4");
    let ext_txt = tree.intern_extension(".txt");
    let (f1_off, f1_len) = tree.append_name("note.txt");
    let (f2_off, f2_len) = tree.append_name("movie.mp4");
    tree.nodes.push(StorageNode {
        parent_idx: 1,
        name_offset: f1_off,
        name_len: f1_len,
        ext_id: ext_txt,
        category_index: K_STORAGE_CATEGORY_DOCUMENTS,
        flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
        logical_bytes: 100,
        allocated_bytes: 4096,
        ..Default::default()
    });
    tree.nodes.push(StorageNode {
        parent_idx: 2,
        name_offset: f2_off,
        name_len: f2_len,
        ext_id: ext_mp4,
        category_index: K_STORAGE_CATEGORY_VIDEOS,
        flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
        logical_bytes: 20_000_000,
        allocated_bytes: 20_000_000,
        modified_time: 133_000_000_000_000_000,
        ..Default::default()
    });

    tree.finalize_rollups_at(false, 133_000_000_000_000_000);
    assert_eq!(tree.nodes[0].logical_bytes, 20_000_100);
    assert_eq!(tree.nodes[0].allocated_bytes, 20_004_096);
    assert_eq!(tree.nodes[0].file_count, 2);
    assert_eq!(tree.nodes[0].folder_count, 2);
    // BigDir moves to slot 1, and movie.mp4's parent_idx is repaired to 1!
    assert_eq!(tree.name_of(1), "BigDir");
    assert_eq!(tree.nodes[4].parent_idx, 1);
    assert_eq!(tree.full_path_of(4), r"C:\Test\BigDir\movie.mp4");
    assert_eq!(tree.top_largest_files, vec![4, 3]);
    assert_eq!(tree.top_largest_folders, vec![1, 2]);
    assert_eq!(tree.recent_large_files, vec![4]);
    assert_eq!(tree.category_breakdown[0].id, "videos");
    assert_eq!(
        StorageTree::classify_extension(".mp4"),
        K_STORAGE_CATEGORY_VIDEOS
    );

    let mut treemap = CushionTreemap::new();
    let opts = TreemapLayoutOptions {
        width: 320.0,
        height: 200.0,
        ..Default::default()
    };
    treemap.build_layout(&tree, &opts);
    assert_eq!(treemap.leaf_tiles().len(), 2);

    let (bgra, w, h) = treemap.render_to_bgra_buffer(&tree, &opts);
    assert_eq!((w, h), (320, 200));
    assert_eq!(bgra.len(), 320 * 200);
    // All rendered pixels must be opaque BGRA8 (alpha = 0xFF).
    assert!(bgra.iter().all(|&px| (px >> 24) == 0xFF));

    for tile in treemap.leaf_tiles() {
        let hit = treemap.hit_test(
            (tile.rect.left + tile.rect.right) * 0.5,
            (tile.rect.top + tile.rect.bottom) * 0.5,
        );
        assert!(hit.hit);
        assert_eq!(hit.node_idx, tile.node_idx);
    }
    assert!(!treemap.hit_test(-1.0, 10.0).hit);
    assert!(!treemap.hit_test(320.0, 10.0).hit);

    let mut cats = CategoryEngine::new();
    assert!(cats.matches("video.MP4", "video"));
    assert!(cats.matches("unknown.xyz", "other"));
    cats.load_from_settings(&[("Custom".to_owned(), "foo;bar".to_owned())]);
    assert!(cats.matches("test.FOO", "Custom"));
    assert!(!cats.matches("test.txt", "Custom"));
}

// ---------------------------------------------------------------------------
// 3. FileOperationPolicy, OperationHistory, UndoRedoReconciler & BatchRename
// ---------------------------------------------------------------------------

#[test]
fn file_operation_policy_history_and_batch_rename_staging_rollback() {
    assert!(is_valid_file_name("report.pdf").is_ok());
    assert!(is_valid_file_name("CON.txt").is_err());
    assert!(is_valid_file_name("bad.").is_err());
    assert!(is_valid_file_name("bad ").is_err());
    assert!(is_valid_file_name("a<b").is_err());
    assert!(is_valid_file_name(&"a".repeat(256)).is_err());

    assert!(transfer_paths_overlap(r"C:\Dir", r"C:\Dir\Sub"));
    assert!(!transfer_paths_overlap(r"C:\Dir", r"C:\Dir2"));
    assert!(is_requested_cancellation_failure(-2_147_023_673, true));
    assert!(!is_requested_cancellation_failure(-2_147_023_673, false));

    let keep = generate_keep_both_name(r"C:\Dst", "dup.txt", |p| p.ends_with("dup (2).txt"));
    assert_eq!(keep, "dup (3).txt");

    let sources = vec![r"C:\SrcA\dup.txt".to_owned(), r"C:\SrcB\dup.txt".to_owned()];
    let plan = build_transfer_plan(
        &sources,
        r"C:\Dst",
        |_| false,
        |_, _| ConflictDecision {
            choice: ConflictChoice::Replace,
            apply_to_all_remaining: false,
        },
    )
    .unwrap();
    assert_eq!(plan.len(), 2);
    assert!(!plan[0].replaces_existing);
    assert_eq!(plan[1].destination_name, "dup (2).txt");

    let links = build_link_plan(&[r"C:\Src\app.exe".to_owned()], r"C:\Links", |_| false);
    assert_eq!(links[0].destination_name, "app.exe.lnk");

    let restore = build_restore_plan(
        &[ReversiblePath {
            original_path: r"C:\Work\old.txt".to_owned(),
            resulting_path: r"C:\Recycle\old.txt".to_owned(),
            shell_item_id: vec![],
        }],
        |p| p.ends_with(r"old.txt"),
        |_, _| ConflictDecision {
            choice: ConflictChoice::KeepBoth,
            apply_to_all_remaining: false,
        },
    )
    .unwrap();
    assert_eq!(restore[0].destination_name, "old (2).txt");

    assert_eq!(
        evaluate_replacement_safety(
            1,
            false,
            &[ReversiblePath {
                original_path: r"C:\A\x.txt".to_owned(),
                resulting_path: r"C:\Dst\x.txt".to_owned(),
                shell_item_id: vec![],
            }],
            &[ReplacementTarget {
                source: r"C:\B\x.txt".to_owned(),
                destination: r"C:\Dst\x.txt".to_owned(),
            }],
        ),
        ReplacementSafety::Overlap
    );

    // OperationHistory & UndoRedoReconciler
    let mut history = OperationHistory::new();
    history.push_rename(r"C:\a.txt".to_owned(), r"C:\b.txt".to_owned());
    assert_eq!(history.len(), 1);

    let mut rec = UndoRedoReconciler::new();
    rec.record_completed_normal(ReversibleOperation {
        kind: ReversibleOperationKind::Rename,
        paths: vec![ReversiblePath {
            original_path: r"C:\a.txt".to_owned(),
            resulting_path: r"C:\b.txt".to_owned(),
            shell_item_id: vec![],
        }],
    });
    let (tok, _) = rec.begin_undo().unwrap();
    assert!(rec.reconcile_terminal(tok, false));
    assert_eq!(rec.undo.len(), 1);
    assert!(rec.redo.is_empty());

    let (tok2, _) = rec.begin_undo().unwrap();
    assert!(rec.reconcile_terminal(tok2, true));
    assert!(rec.undo.is_empty());
    assert_eq!(rec.redo.len(), 1);

    // BatchRename regex, counter, case, invalid regex, duplicate detection & 2-phase swap rollback
    let batch_sources = vec![r"C:\Dir\A.txt".to_owned(), r"C:\Dir\B.txt".to_owned()];
    let mut opts = BatchRenameOptions {
        use_regex: true,
        find_text: "^(.+)$".to_owned(),
        replace_text: "$1_item".to_owned(),
        add_counter: true,
        start_number: 1,
        step_number: 1,
        zero_pad: 2,
        case_transform: BatchRenameCase::Lowercase,
        ..Default::default()
    };
    let batch_plan = compute_batch_rename_plan(&batch_sources, &opts, |_| false, |_| false);
    assert_eq!(batch_plan[0].proposed_name, "a_item_01.txt");
    assert_eq!(batch_plan[1].proposed_name, "b_item_02.txt");
    assert!(!batch_plan[0].has_error);

    opts.find_text = "[unclosed".to_owned();
    let bad_plan = compute_batch_rename_plan(&batch_sources, &opts, |_| false, |_| false);
    assert!(bad_plan.iter().all(|e| e.has_error));

    let swap_entries = vec![
        BatchRenameEntry {
            source_path: r"C:\Dir\A.txt".to_owned(),
            original_name: "A.txt".to_owned(),
            proposed_name: "B.txt".to_owned(),
            changed: true,
            has_error: false,
            error_reason: String::new(),
        },
        BatchRenameEntry {
            source_path: r"C:\Dir\B.txt".to_owned(),
            original_name: "B.txt".to_owned(),
            proposed_name: "A.txt".to_owned(),
            changed: true,
            has_error: false,
            error_reason: String::new(),
        },
    ];
    let staged = plan_two_phase_batch_rename(&swap_entries, 42, 1, |_| false).unwrap();
    assert_eq!(staged.len(), 2);
    assert!(staged[0].staging_path.ends_with(".ff_batch_42_1.tmp"));
    let rollback = build_phase2_rollback_steps(&staged, 1);
    assert_eq!(rollback.len(), 3);
    assert_eq!(rollback[0].from, r"C:\Dir\B.txt");
    assert_eq!(rollback[0].to, staged[0].staging_path);
    assert_eq!(rollback[1].to, r"C:\Dir\B.txt");
    assert_eq!(rollback[2].to, r"C:\Dir\A.txt");
}

// ---------------------------------------------------------------------------
// 4. CommandRegistry & ShortcutMap
// ---------------------------------------------------------------------------

#[test]
fn command_registry_baseline_commands_and_shortcut_map_conflict_rejection() {
    let invocations = Arc::new(AtomicUsize::new(0));
    let inv_clone = Arc::clone(&invocations);

    let mut reg = CommandRegistry::new();
    assert!(register_baseline_commands(&mut reg, &move |_| {
        let c = Arc::clone(&inv_clone);
        Arc::new(move |_| {
            c.fetch_add(1, Ordering::Relaxed);
        })
    }));
    assert_eq!(reg.commands().len(), 55);

    // Duplicate command registration is rejected.
    assert!(!reg.register(reg.commands()[0].clone()));

    let ctx_empty = CommandContext::default();
    let ctx_single_file = CommandContext {
        selection_kind: SelectionKind::SingleFile,
        ..Default::default()
    };
    let ctx_non_browse = CommandContext {
        browse_workspace: false,
        ..Default::default()
    };

    assert_eq!(
        classify_selection(&[SelectionItem {
            path: r"C:\a.txt".to_owned(),
            is_directory: false,
        }]),
        SelectionKind::SingleFile
    );
    assert!(!command_enabled(
        reg.find("file.paste").unwrap(),
        &ctx_non_browse
    ));
    assert!(command_uses_selection(reg.find("file.copy").unwrap()));
    assert!(!reg.invoke("file.copy", &ctx_empty, &[]));
    assert!(reg.invoke("file.copy", &ctx_single_file, &[r"C:\a.txt".to_owned()]));
    assert_eq!(invocations.load(Ordering::Relaxed), 1);

    assert!(is_shortcut_dispatch_allowed(ShortcutScope::Global, true));
    assert!(!is_shortcut_dispatch_allowed(
        ShortcutScope::ActiveView,
        true
    ));
    assert!(
        reg.find("file.copy")
            .unwrap()
            .applicability
            .intersects(SelectionApplicability::SINGLE_FILE)
    );

    let mut shortcuts = ShortcutMap::new();
    shortcuts.reset_defaults(&reg);
    let ctrl_c = KeyChord::new(b'C' as u16, KeyModifiers::CONTROL);
    let ctrl_q = KeyChord::new(b'Q' as u16, KeyModifiers::CONTROL);
    assert_eq!(format_key_chord(ctrl_c), "Ctrl+C");
    assert_eq!(ShortcutMap::parse_key_chord("Ctrl+Q"), Some(ctrl_q));

    // Conflict with existing Ctrl+C rejected when reassign_conflict = false.
    assert_eq!(
        shortcuts.rebind("file.cut", ctrl_c, false),
        RebindResult::Conflict
    );
    // Unknown command rejected.
    assert_eq!(
        shortcuts.rebind("nonexistent.cmd", ctrl_q, false),
        RebindResult::UnknownCommand
    );
    // Valid rebind + JSON roundtrip.
    assert_eq!(
        shortcuts.rebind("file.copy", ctrl_q, false),
        RebindResult::Applied
    );
    let saved = shortcuts.save_json_str().unwrap();
    let mut reloaded = ShortcutMap::new();
    assert!(reloaded.load_json_str(&saved, &reg, |_| {}));
    assert_eq!(reloaded.find_by_command("file.copy").unwrap().chord, ctrl_q);

    // Duplicate commandId in JSON rejected.
    let dup_cmd_json = r#"{"version":1,"bindings":[{"commandId":"file.copy","unbound":true},{"commandId":"file.copy","unbound":true}]}"#;
    assert!(!reloaded.load_json_str(dup_cmd_json, &reg, |_| {}));

    // Duplicate chord conflict in JSON rejected.
    let dup_chord_json = format!(
        r#"{{"version":1,"bindings":[{{"commandId":"file.copy","key":{},"modifiers":"C"}},{{"commandId":"file.cut","key":{},"modifiers":"C"}}]}}"#,
        vk::F2,
        vk::F2
    );
    assert!(!reloaded.load_json_str(&dup_chord_json, &reg, |_| {}));

    // Palette search excludes hidden aliases and finds visible commands.
    let results = search_commands(&reg, &shortcuts, &ctx_empty, "Toggle Dual Pane");
    assert!(
        results
            .iter()
            .all(|r| r.command.command_id != "navigation.toggle-column-view")
    );
    assert!(
        results
            .iter()
            .any(|r| r.command.command_id == "navigation.toggle-dual-pane")
    );
}

// ---------------------------------------------------------------------------
// 5. Preview pure decoders & sniffers
// ---------------------------------------------------------------------------

#[test]
fn preview_pure_decoders_sniffers_zip_exif_and_cloud_attributes() {
    assert!(is_cloud_placeholder_attributes(FILE_ATTRIBUTE_OFFLINE));
    assert!(is_cloud_placeholder_attributes(
        FILE_ATTRIBUTE_RECALL_ON_OPEN
    ));
    assert!(is_cloud_placeholder_attributes(
        FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
    ));
    assert!(!is_cloud_placeholder_attributes(0x20));

    assert!(is_image_preview_extension("photo.PNG"));
    assert!(is_archive_preview_extension("bundle.zip"));
    assert!(is_shell_thumbnail_preview_extension("doc.pdf"));
    assert!(is_text_extension_match("README"));
    assert!(is_known_binary_extension("app.exe"));

    assert!(!sniff_text_content(&[b'a', 0, b'b']));
    assert!(sniff_text_content(b"hello\nworld\t123"));
    assert_eq!(text_preview_byte_budget(0), K_DEFAULT_TEXT_PREVIEW_BYTES);
    assert_eq!(
        text_preview_byte_budget(1024 * 1024),
        K_MAX_TEXT_PREVIEW_BYTES
    );

    let utf8 = decode_text_preview(b"\xEF\xBB\xBFhello", false);
    assert_eq!(utf8.kind, PreviewKind::Text);
    assert_eq!(utf8.state, PreviewState::Ready);
    assert_eq!(utf8.text, "hello");

    let mut utf16_le = vec![0xFFu8, 0xFE];
    for u in "le_ok".encode_utf16() {
        utf16_le.extend_from_slice(&u.to_le_bytes());
    }
    assert_eq!(decode_text_preview(&utf16_le, false).text, "le_ok");

    let mut utf16_be = vec![0xFEu8, 0xFF];
    for u in "be_ok".encode_utf16() {
        utf16_be.extend_from_slice(&u.to_be_bytes());
    }
    assert_eq!(decode_text_preview(&utf16_be, false).text, "be_ok");

    let many_lines = "x\n".repeat(4005);
    let trunc = decode_text_preview(many_lines.as_bytes(), false);
    assert!(trunc.truncated);
    assert_eq!(
        trunc.text.matches('\n').count(),
        K_TEXT_PREVIEW_LINE_CEILING
    );

    // ZIP EOCD + Central Directory
    let mut cd = Vec::new();
    cd.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
    cd.extend_from_slice(&[0u8; 20]);
    cd.extend_from_slice(&42u32.to_le_bytes());
    cd.extend_from_slice(&5u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&[0u8; 12]);
    cd.extend_from_slice(b"a.txt");

    let mut eocd = [0u8; 22];
    eocd[0..4].copy_from_slice(&0x0605_4B50u32.to_le_bytes());
    eocd[10..12].copy_from_slice(&1u16.to_le_bytes());
    eocd[12..16].copy_from_slice(&(cd.len() as u32).to_le_bytes());
    eocd[16..20].copy_from_slice(&0u32.to_le_bytes());

    let mut zip_buf = cd;
    zip_buf.extend_from_slice(&eocd);
    let zip_res = parse_zip_preview_from_bytes(&zip_buf).unwrap();
    assert!(zip_res.is_archive_listing);
    assert!(zip_res.text.contains("a.txt   (42 B)"));

    let xform = exif_transform_for_orientation(6);
    assert_eq!(xform.rotation_degrees, 90);
    assert!(xform.swaps_dimensions);
    assert_eq!(apply_exif_dimensions(4000, 3000, 6), (3000, 4000));
    assert_eq!(scale_preview_dimensions(3200, 1600, 1600), (1600, 800));
    assert_eq!(
        validate_image_preview_dimensions(20_000, 100),
        Err(PreviewState::TooLarge)
    );
    assert!(preview_selection_equivalent(None, None));
    assert!(resolve_preview_state_presentation(PreviewState::CloudPlaceholder).is_some());
    let letterbox = compute_letterbox_rect(RectF::new(0.0, 0.0, 200.0, 100.0), 100.0, 100.0);
    assert!((letterbox.left - 50.0).abs() < 1e-3);
}
