//! Headless seams ported from `src/ui/include/ffui/*.h`.

pub mod address_bar_focus;
pub mod async_result_gate;
pub mod async_work_admission;
pub mod chrome_layout;
pub mod chrome_tab_traversal;
pub mod column_visibility;
pub mod details_aggregate_state;
pub mod details_layout;
pub mod dialog_focus_return;
pub mod display_path;
pub mod drop_feedback_layout;
pub mod gui_show_command;
pub mod home_layout;
pub mod icon_lru;
pub mod native_overlay_layout;
pub mod palette_focus;
pub mod responsive_layout;
pub mod search_filters_disclosure;
pub mod search_layout;
pub mod search_result_metadata;
pub mod search_row_layout;
pub mod search_snapshot_refresh;
pub mod search_tab_order;
pub mod selection_diagnostics;
pub mod selection_identity;
pub mod settings_pages;
pub mod shell_layout;
pub mod sidebar_destinations;
pub mod snapshot_aggregate;
pub mod snapshot_freshness;
pub mod snapshot_path_lookup;
pub mod storage_layout;
pub mod storage_percentage;
pub mod storage_radio_state;
pub mod storage_ranking;
pub mod storage_visibility;
pub mod treemap_layout;
pub mod treemap_semantics;
pub mod uia_events;
pub mod uia_identity;
pub mod uia_lifetime;
pub mod uia_surface;
pub mod window_probe;

pub use window_probe::{WindowId, WindowProbe};

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet, HashMap};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ff_protocol::snapshot_format::{
        DirectoryEnumerationStatus, SnapshotDirectory, SnapshotDirectoryEntry,
    };

    use super::address_bar_focus::*;
    use super::async_result_gate::*;
    use super::async_work_admission::*;
    use super::chrome_tab_traversal::*;
    use super::dialog_focus_return::*;
    use super::gui_show_command::*;
    use super::icon_lru::*;
    use super::palette_focus::*;
    use super::search_tab_order::*;
    use super::selection_identity::*;
    use super::settings_pages::*;
    use super::snapshot_aggregate::*;
    use super::snapshot_freshness::*;
    use super::snapshot_path_lookup::*;
    use super::storage_percentage::*;
    use super::storage_ranking::*;
    use super::treemap_layout::*;
    use super::treemap_semantics::*;
    use super::uia_events::*;
    use super::uia_identity::*;
    use super::uia_lifetime::*;
    use super::window_probe::{WindowId, WindowProbe};

    struct MockProbe {
        states: HashMap<usize, (bool, bool)>, // id -> (visible, enabled)
    }

    impl WindowProbe for MockProbe {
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

    struct MockTask(bool);
    impl AsyncTaskHandle for MockTask {
        fn is_finished(&self) -> bool {
            self.0
        }
    }

    #[test]
    fn async_gate_admission_and_icon_lru() {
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

        let mut work = vec![MockTask(false), MockTask(false)];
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
    fn snapshot_freshness_lookup_and_reparse_safe_aggregate() {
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
    }

    #[test]
    fn selection_identity_preserves_frn_and_blocks_downgrade() {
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
    fn treemap_containment_non_overlap_catch_all_and_hit_test() {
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
        let synth = &nodes[6];
        assert!(synth.synthetic);
        assert_eq!(synth.aggregate_item_count, 3);
        assert_eq!(synth.total_size_bytes, 35);
        assert_eq!(rects.len(), 4);

        const EPS: f32 = 1e-3;
        for (i, r) in rects.iter().enumerate() {
            assert!(
                r.x.is_finite() && r.y.is_finite() && r.width.is_finite() && r.height.is_finite()
            );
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

        let info = build_treemap_item_metadata(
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
        assert!(info.invokable);
        assert!(info.full_description.contains("BigA"));
    }

    #[test]
    fn storage_ranking_percentage_and_uia_contracts() {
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
    fn window_probe_focus_and_settings_pages_seams() {
        let mut states = HashMap::new();
        states.insert(1, (true, true)); // owner
        states.insert(2, (true, true)); // chrome
        states.insert(3, (true, true)); // control 1
        states.insert(4, (false, true)); // hidden control
        states.insert(5, (true, false)); // disabled control
        states.insert(6, (true, true)); // control 2
        let probe = MockProbe { states };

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
    }
}
