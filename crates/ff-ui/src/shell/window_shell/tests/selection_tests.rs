//! Commands act on the selection of the view on screen, never on a list hidden behind it (S1).

use ff_ui_core::storage::{
    K_STORAGE_FLAG_ALLOCATED_KNOWN, K_STORAGE_FLAG_DIR, StorageNode, StorageTree,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_DOWN, VK_HOME};

use super::*;

const HIDDEN: [&str; 2] = [r"C:\Work\hidden_a.txt", r"C:\Work\hidden_b.txt"];

fn file(path: &str, frn: u64) -> ExplorerFileItem {
    ExplorerFileItem {
        name: file_name_of(path),
        full_path: path.to_owned(),
        volume_row_id: 1,
        frn,
        ..Default::default()
    }
}

/// Fills the list of a pane and selects every row, as a user who then opens another view.
fn select_rows(shell: &mut WindowShell, pane_idx: usize) {
    let rows = HIDDEN
        .iter()
        .zip(1..)
        .map(|(p, frn)| file(p, frn))
        .collect();
    shell.panes[pane_idx].file_list.set_items(rows, false);
    shell.panes[pane_idx].file_list.select_all();
    assert_eq!(shell.panes[pane_idx].file_list.selected_count(), 2);
}

fn special_locations() -> [String; 5] {
    [
        "Home".to_owned(),
        "This PC".to_owned(),
        "Gallery".to_owned(),
        format!(r"{K_SPECIAL_DISK_MAP_PREFIX}C:\Scan"),
        format!(r"{K_SPECIAL_STORAGE_ANALYSIS_PREFIX}C:\Scan"),
    ]
}

fn show(shell: &mut WindowShell, location: &str) {
    if location == "Home" {
        shell.workspace.navigate(NavigationLocation::home());
    } else {
        shell.workspace.navigate_path(location);
    }
}

/// `C:\Scan` with the folder `sub` holding `big.bin`.
fn scanned_tree() -> Arc<StorageTree> {
    let mut tree = StorageTree::new();
    tree.root_path = r"C:\Scan".to_owned();
    for (idx, name) in ["Scan", "sub", "big.bin"].into_iter().enumerate() {
        let (name_offset, name_len) = tree.append_name(name);
        let is_dir = idx < 2;
        let bytes = if is_dir { 0 } else { 5_000 };
        tree.nodes.push(StorageNode {
            parent_idx: if idx == 0 { u32::MAX } else { idx as u32 - 1 },
            first_child_idx: if is_dir { idx as u32 + 1 } else { 0 },
            child_count: u32::from(is_dir),
            name_offset,
            name_len,
            logical_bytes: bytes,
            allocated_bytes: bytes,
            flags: K_STORAGE_FLAG_ALLOCATED_KNOWN | if is_dir { K_STORAGE_FLAG_DIR } else { 0 },
            ..Default::default()
        });
    }
    tree.finalize_rollups_at(false, 1);
    Arc::new(tree)
}

#[test]
fn commands_ignore_a_selection_hidden_behind_another_view() {
    for location in special_locations() {
        for pane_idx in [0usize, 1] {
            let mut shell = new_headless_shell_for_uia_test();
            if pane_idx == 1 {
                shell.workspace.enable_dual_pane();
                shell.workspace.activate_pane(1);
            }
            select_rows(&mut shell, pane_idx);
            show(&mut shell, &location);
            let shown = location_of(shell.workspace.active_context());

            assert!(shell.active_selected_paths().is_empty(), "{location}");
            assert!(!shell.has_active_selection(), "{location}");
            let ctx = shell.build_command_context();
            assert_eq!((ctx.has_selection, ctx.selection_count), (false, 0));

            for command in [
                "file.delete",
                "file.delete-permanently",
                "file.duplicate",
                "file.compress-zip",
                "file.rename",
                "item.open",
                "view.quick-look",
            ] {
                shell.execute_command_id(command);
                assert!(
                    !shell.file_ops.has_outstanding_work(),
                    "{command} acted on a hidden selection in {location}"
                );
            }
            assert_eq!(location_of(shell.workspace.active_context()), shown);
            shell.execute_action(ShellAction::InspectorDelete(Vec::new()));
            assert!(!shell.file_ops.has_outstanding_work(), "{location}");

            shell.inspector_mode = InspectorPaneMode::Details;
            shell.update_inspector_selection();
            assert_eq!(shell.inspector.retained_item_count(), 0, "{location}");
            assert!(shell.inspector.multi_selection_summary().is_none());
        }
    }
}

#[test]
fn select_all_leaves_a_hidden_list_alone() {
    for location in special_locations() {
        let mut shell = new_headless_shell_for_uia_test();
        select_rows(&mut shell, 0);
        shell.panes[0].file_list.clear_selection();
        show(&mut shell, &location);
        shell.execute_command_id("selection.select-all");
        assert_eq!(shell.panes[0].file_list.selected_count(), 0, "{location}");
    }
}

#[test]
fn leaving_a_folder_drops_its_rows() {
    let mut shell = new_headless_shell_for_uia_test();
    select_rows(&mut shell, 0);
    shell.navigate_to_input("This PC", true);
    assert!(shell.panes[0].file_list.items().is_empty());
    assert!(shell.panes[0].current_loaded_path.is_empty());
}

#[test]
fn commands_act_on_the_selection_of_the_special_view_itself() {
    let mut shell = new_headless_shell_for_uia_test();
    select_rows(&mut shell, 0);
    show(&mut shell, "This PC");
    shell.this_pc_view.set_folders(Vec::new());
    shell.this_pc_view.set_drives(vec![DriveMetadata {
        root_path: r"Q:\".to_owned(),
        ..Default::default()
    }]);
    assert!(shell.this_pc_view.on_key_down(VK_HOME.0));
    assert_eq!(shell.active_selected_paths(), [r"Q:\"]);

    show(&mut shell, &special_locations()[3]);
    shell.disk_map.set_scope_path(r"C:\Scan");
    shell.disk_map.set_tree(Some(scanned_tree()));
    // The scanned folder is marked from the start; the user has not picked it.
    assert_eq!(shell.disk_map.selected_path(), r"C:\Scan");
    assert!(shell.active_selected_paths().is_empty());
    shell.disk_map.select_path_for_test(r"C:\Scan\sub\big.bin");
    assert_eq!(shell.active_selected_paths(), [r"C:\Scan\sub\big.bin"]);
    shell.update_inspector_selection();
    assert_eq!(shell.inspector.retained_item_count(), 1);
    shell.execute_command_id("file.delete-permanently");
    assert!(shell.file_ops.has_outstanding_work());
}

/// A double-click selects the folder and opens it. Delete is then for something in it.
#[test]
fn the_folder_that_fills_the_disk_map_is_not_a_target() {
    with_window(|shell| {
        show(shell, &special_locations()[3]);
        shell.disk_map.set_scope_path(r"C:\Scan");
        shell.disk_map.set_tree(Some(scanned_tree()));
        shell.inspector_mode = InspectorPaneMode::Details;
        shell.disk_map.select_path_for_test(r"C:\Scan\sub");
        shell.update_inspector_selection();
        assert_eq!(shell.active_selected_paths(), [r"C:\Scan\sub"]);
        assert_eq!(shell.inspector.retained_item_count(), 1);

        shell.disk_map.zoom_to_path_for_test(r"C:\Scan\sub");
        shell.drain_actions();
        assert!(shell.active_selected_paths().is_empty());
        assert_eq!(shell.inspector.retained_item_count(), 0);

        // The folder around it would take it along.
        shell.disk_map.select_path_for_test(r"C:\Scan");
        assert!(shell.active_selected_paths().is_empty());
        shell.disk_map.select_path_for_test(r"C:\Scan\sub\big.bin");
        assert_eq!(shell.active_selected_paths(), [r"C:\Scan\sub\big.bin"]);
    });
}

#[test]
fn search_opened_from_home_acts_on_the_results() {
    let mut shell = new_headless_shell_for_uia_test();
    show(&mut shell, "Home");
    shell.home_view.populate_defaults(&[], &[], &[]);
    shell.home_view.on_key_down(VK_DOWN.0);
    select_rows(&mut shell, 0);
    shell.panes[0].search_state.active = true;
    assert_eq!(shell.active_selected_paths(), HIDDEN);
    assert!(shell.has_active_selection());
    shell.update_inspector_selection();
    assert_eq!(
        shell
            .inspector
            .multi_selection_summary()
            .map(|summary| summary.total_count),
        Some(2)
    );
}

#[test]
fn a_drop_never_lands_in_a_folder_hidden_behind_another_view() {
    let mut shell = new_headless_shell_for_uia_test();
    shell.workspace.enable_dual_pane();
    shell.workspace.activate_pane(1);
    shell.workspace.navigate_path(r"C:\Work\right");
    shell.workspace.activate_pane(0);
    shell.panes[0].current_loaded_path = r"C:\Work".to_owned();
    shell.panes[1].current_loaded_path = r"C:\Work\right".to_owned();
    shell.left_pane_rect = RectF::new(240.0, 126.0, 600.0, 700.0);
    shell.right_pane_rect = RectF::new(600.0, 126.0, 1000.0, 700.0);
    let destination = |shell: &mut WindowShell, x: i32| {
        let mut payload = DropQueryPayload {
            pt: POINTL { x, y: 600 },
            destination: String::new(),
        };
        shell.handle_message(
            HWND::default(),
            K_WM_APP_QUERY_DROP_TARGET,
            WPARAM(0),
            LPARAM(&raw mut payload as isize),
        );
        payload.destination
    };
    assert_eq!(destination(&mut shell, 300), r"C:\Work");
    assert_eq!(destination(&mut shell, 800), r"C:\Work\right");
    for location in special_locations() {
        show(&mut shell, &location);
        assert_eq!(destination(&mut shell, 300), "", "{location}");
        assert_eq!(destination(&mut shell, 800), "", "{location}");
    }
}

#[test]
fn the_menu_key_opens_the_menu_of_the_selection_on_screen() {
    let mut shell = new_headless_shell_for_uia_test();
    show(&mut shell, r"C:\Work");
    let Some(ShellAction::FileContextMenu(None, _, 0)) = shell.keyboard_menu_action() else {
        panic!("an empty folder has its own menu");
    };
    select_rows(&mut shell, 0);
    let Some(ShellAction::FileContextMenu(Some(index), _, 0)) = shell.keyboard_menu_action() else {
        panic!("the selected rows have a menu");
    };
    assert!(shell.panes[0].file_list.selected_indices().contains(&index));

    // Like the other keys, it leaves the list alone while the sidebar has the focus.
    shell.focus_region = FocusRegion::Sidebar;
    assert!(shell.keyboard_menu_action().is_none());
    shell.focus_region = FocusRegion::CenterView;

    // The rows behind another view are not on screen.
    show(&mut shell, "Home");
    assert!(!matches!(
        shell.keyboard_menu_action(),
        Some(ShellAction::FileContextMenu(..))
    ));
}
