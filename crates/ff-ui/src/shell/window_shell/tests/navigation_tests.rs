//! Searches, tabs, panes and settings as the user moves around (S5-S7, S10-S12, S15).

use super::*;

fn search(shell: &mut WindowShell, query: &str) {
    shell.chrome.set_search_text(query, false);
    shell.on_search_query_changed(query);
    let pane_idx = shell.workspace.active_pane_index();
    assert!(shell.panes[pane_idx].search_state.active);
}

fn current_view(shell: &WindowShell) -> ExplorerViewKind {
    location_to_view_kind(&location_of(shell.workspace.active_context()))
}

#[test]
fn up_from_a_drive_leads_to_this_pc() {
    let mut shell = new_headless_shell_for_uia_test();
    shell.workspace.navigate_path(r"C:\");
    shell.execute_action(ShellAction::Up);
    assert_eq!(current_view(&shell), ExplorerViewKind::ThisPc);
    shell.execute_action(ShellAction::Up);
    assert_eq!(current_view(&shell), ExplorerViewKind::Home);
    // A session saved after the old "Up" holds the empty path.
    shell.workspace.navigate_path("");
    assert_eq!(current_view(&shell), ExplorerViewKind::ThisPc);
}

#[test]
fn refresh_repeats_the_search_on_screen() {
    let tmp = TempDir::new().expect("tempdir");
    let mut shell = new_headless_shell_for_uia_test();
    for location in [tmp.path().to_str().unwrap(), "This PC"] {
        shell.workspace.navigate_path(location);
        shell.sync_ui_to_active_context(true);
        search(&mut shell, "report");
        shell.execute_action(ShellAction::Refresh);
        assert_eq!(shell.effective_active_view_kind(), ExplorerViewKind::Search);
        assert_eq!(shell.panes[0].search_state.query, "report", "{location}");
    }
}

#[test]
fn going_nowhere_keeps_the_search_on_screen() {
    let tmp = TempDir::new().expect("tempdir");
    let mut shell = new_headless_shell_for_uia_test();
    shell.workspace.start_at(NavigationLocation::from_path(
        tmp.path().to_string_lossy().into_owned(),
    ));
    shell.sync_ui_to_active_context(true);
    search(&mut shell, "report");
    let missing = tmp.path().join("missing").to_string_lossy().into_owned();
    for action in [
        ShellAction::NavigatePath("not a path".to_owned()),
        ShellAction::NavigatePath(missing),
        ShellAction::Back,
        ShellAction::Forward,
    ] {
        shell.execute_action(action);
        assert_eq!(shell.panes[0].search_state.query, "report");
        assert_eq!(shell.effective_active_view_kind(), ExplorerViewKind::Search);
    }
    shell.execute_action(ShellAction::NavigatePath("This PC".to_owned()));
    assert_eq!(shell.effective_active_view_kind(), ExplorerViewKind::ThisPc);
}

#[test]
fn the_search_box_shows_the_search_of_the_active_pane() {
    with_window(|shell| {
        shell.workspace.enable_dual_pane();
        search(shell, "report");
        shell.focus_region = FocusRegion::CenterView;
        assert!(shell.handle_global_shortcut(VK_F6.0, false));
        assert_eq!(shell.workspace.active_pane_index(), 1);
        assert_eq!(shell.chrome.search_text(), "");

        shell.recompute_layout();
        let (hwnd, rect) = (shell.hwnd, shell.left_pane_rect);
        let scale = shell.renderer.dpi_scale().max(1.0);
        let at = |v: f32| (v * scale) as isize & 0xFFFF;
        let point = LPARAM(at(rect.left + 20.0) | (at(rect.bottom - 20.0) << 16));
        for message in [WM_LBUTTONDOWN, WM_LBUTTONUP] {
            shell.handle_message(hwnd, message, WPARAM(0), point);
        }
        assert_eq!(shell.workspace.active_pane_index(), 0);
        assert_eq!(shell.chrome.search_text(), "report");
    });
}

#[test]
fn a_search_does_not_follow_into_another_tab_or_layout() {
    with_window(|shell| {
        shell.workspace.start_at(NavigationLocation::home());
        shell.workspace.enable_dual_pane();
        shell.workspace.activate_pane(1);
        search(shell, "report");
        shell.workspace.activate_pane(0);
        shell.execute_action(ShellAction::NewTab(None));
        assert!(!shell.panes[1].search_state.active);

        search(shell, "report");
        shell.execute_action(ShellAction::ToggleSplitPane);
        assert!(!shell.panes[0].search_state.active);
        assert_eq!(shell.chrome.search_text(), "");
    });
}

#[test]
fn a_theme_change_keeps_the_view_the_user_chose() {
    let mut shell = new_headless_shell_for_uia_test();
    shell.panes[0]
        .file_list
        .set_display_mode(FileDisplayMode::LargeIcons);
    shell.handle_message(HWND::default(), WM_THEMECHANGED, WPARAM(0), LPARAM(0));
    assert_eq!(
        shell.panes[0].file_list.display_mode(),
        FileDisplayMode::LargeIcons
    );

    let mut next = shell.settings.clone();
    next.show_hidden_files = !next.show_hidden_files;
    shell.apply_reloaded_settings(next.clone());
    assert_eq!(
        shell.panes[0].file_list.display_mode(),
        FileDisplayMode::LargeIcons
    );

    // Choosing another default still applies at once.
    next.default_view_mode = BrowseViewMode::Grid;
    shell.apply_reloaded_settings(next.clone());
    next.default_view_mode = BrowseViewMode::Details;
    shell.apply_reloaded_settings(next);
    assert_eq!(
        shell.panes[0].file_list.display_mode(),
        FileDisplayMode::Details
    );
}

#[test]
fn a_cleared_notice_stops_its_timer() {
    with_window(|shell| {
        shell.set_transient_status("Copied 1 item(s)");
        let hwnd = shell.hwnd;
        shell.handle_message(hwnd, WM_TIMER, WPARAM(K_TIMER_NOTICE_CLEAR), LPARAM(0));
        assert!(shell.transient_status.is_empty());
        // SAFETY: Querying a timer of a live window of this thread.
        assert!(unsafe { KillTimer(Some(hwnd), K_TIMER_NOTICE_CLEAR) }.is_err());
    });
}

/// The engine may be unable to deliver a folder that this process reads without trouble.
#[test]
fn an_engine_failure_does_not_empty_a_readable_folder() {
    let tmp = TempDir::new().expect("tempdir");
    let path = tmp.path().to_string_lossy().into_owned();
    let mut shell = shell_with_folder_worker(|_| {
        Some(SnapshotDirectory {
            status: DirectoryEnumerationStatus::Success,
            entries: vec![SnapshotDirectoryEntry {
                name: "kept.txt".encode_utf16().collect(),
                ..Default::default()
            }],
            ..Default::default()
        })
    });
    shell.workspace.navigate_path(&path);
    let fail = |shell: &mut WindowShell, reason: DirectoryErrorReason| {
        let msg = Box::into_raw(Box::new(DirectoryErrorMsg {
            path: path.clone(),
            reason,
        }));
        shell.handle_message(
            HWND::default(),
            K_WM_APP_ENGINE_DIRECTORY_ERROR,
            WPARAM(0),
            LPARAM(msg as isize),
        );
    };
    for reason in [
        DirectoryErrorReason::PublishFailed,
        DirectoryErrorReason::EnumerationFailed,
    ] {
        // The answer of the engine may come before or after that of the disk.
        shell.sync_ui_to_active_context(true);
        fail(&mut shell, reason);
        settle_folder_work(&mut shell);
        assert_eq!(shell.panes[0].file_list.items().len(), 1, "{reason:?}");
        fail(&mut shell, reason);
        settle_folder_work(&mut shell);
        assert_eq!(shell.panes[0].file_list.items().len(), 1, "{reason:?}");

        // An earlier listing from the engine is replaced by one from the disk.
        shell.panes[0].current_dir_from_snapshot = true;
        shell.panes[0].cached_listing = None;
        shell.panes[0]
            .file_list
            .set_items(vec![ExplorerFileItem::default(); 2], false);
        fail(&mut shell, reason);
        settle_folder_work(&mut shell);
        assert_eq!(shell.panes[0].file_list.items().len(), 1, "{reason:?}");
    }
    fail(&mut shell, DirectoryErrorReason::AccessDenied);
    assert!(shell.panes[0].file_list.items().is_empty());
}

#[test]
fn a_folder_the_engine_cannot_publish_still_follows_changes() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let tmp = TempDir::new().expect("tempdir");
    let path = tmp.path().to_string_lossy().into_owned();
    let files = Arc::new(AtomicUsize::new(1));
    let reads = Arc::new(AtomicUsize::new(0));
    let slow = Arc::new(AtomicBool::new(false));
    let (on_disk, read_count, is_slow) =
        (Arc::clone(&files), Arc::clone(&reads), Arc::clone(&slow));
    let mut shell = shell_with_folder_worker(move |_| {
        let count = on_disk.load(Ordering::SeqCst);
        read_count.fetch_add(1, Ordering::SeqCst);
        while is_slow.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        Some(SnapshotDirectory {
            status: DirectoryEnumerationStatus::Success,
            entries: (0..count)
                .map(|i| SnapshotDirectoryEntry {
                    name: format!("{i}.txt").encode_utf16().collect(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        })
    });
    shell.workspace.navigate_path(&path);
    shell.sync_ui_to_active_context(true);
    settle_folder_work(&mut shell);
    assert_eq!(shell.panes[0].file_list.items().len(), 1);

    let report = |shell: &mut WindowShell| {
        let msg = Box::into_raw(Box::new(DirectoryErrorMsg {
            path: path.clone(),
            reason: DirectoryErrorReason::PublishFailed,
        }));
        shell.handle_message(
            HWND::default(),
            K_WM_APP_ENGINE_DIRECTORY_ERROR,
            WPARAM(0),
            LPARAM(msg as isize),
        );
    };
    files.store(2, Ordering::SeqCst);
    report(&mut shell);
    settle_folder_work(&mut shell);
    assert_eq!(shell.panes[0].file_list.items().len(), 2);

    // Changes during a slow read let it finish, and lead to one more.
    slow.store(true, Ordering::SeqCst);
    report(&mut shell);
    while reads.load(Ordering::SeqCst) < 3 {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    files.store(3, Ordering::SeqCst);
    let in_progress = shell.panes[0].latest_load_req_id;
    report(&mut shell);
    report(&mut shell);
    assert_eq!(shell.panes[0].latest_load_req_id, in_progress);
    slow.store(false, Ordering::SeqCst);
    settle_folder_work(&mut shell);
    assert_eq!(shell.panes[0].file_list.items().len(), 3);
    assert_eq!(reads.load(Ordering::SeqCst), 4);
}

/// Along with the error, the engine publishes an empty listing for the folder.
#[test]
fn an_empty_listing_after_an_engine_failure_does_not_empty_a_readable_folder() {
    let tmp = TempDir::new().expect("tempdir");
    let path = tmp.path().to_string_lossy().into_owned();
    let mut shell = shell_with_folder_worker(|_| {
        Some(SnapshotDirectory {
            status: DirectoryEnumerationStatus::Success,
            entries: vec![SnapshotDirectoryEntry {
                name: "kept.txt".encode_utf16().collect(),
                ..Default::default()
            }],
            ..Default::default()
        })
    });
    let publish = |shell: &WindowShell, status| {
        shell.engine.set_cached_snapshot_for_testing(
            crate::shell::engine_client::SnapshotReadResult {
                generation: 1,
                directories: std::iter::once((
                    normalize_folder_path(&path).encode_utf16().collect(),
                    SnapshotDirectory {
                        status,
                        ..Default::default()
                    },
                ))
                .collect(),
            },
        );
    };
    shell.workspace.navigate_path(&path);

    // Opening the folder with such a listing already there reads the disk.
    publish(&shell, DirectoryEnumerationStatus::IoError);
    shell.sync_ui_to_active_context(true);
    settle_folder_work(&mut shell);
    assert_eq!(shell.panes[0].file_list.items().len(), 1);

    // One that arrives later changes nothing.
    assert!(shell.refresh_pane_from_snapshot(0, &path).is_none());
    settle_folder_work(&mut shell);
    assert_eq!(shell.panes[0].file_list.items().len(), 1);

    // The engine recovers with what it had before, while the disk is still being read.
    publish(&shell, DirectoryEnumerationStatus::Success);
    let _ = shell.refresh_pane_from_snapshot(0, &path);
    publish(&shell, DirectoryEnumerationStatus::IoError);
    let _ = shell.refresh_pane_from_snapshot(0, &path);
    assert!(shell.panes[0].file_list.is_loading());
    publish(&shell, DirectoryEnumerationStatus::Success);
    let _ = shell.refresh_pane_from_snapshot(0, &path);
    assert!(!shell.panes[0].file_list.is_loading());

    // What the engine did find out is still shown.
    publish(&shell, DirectoryEnumerationStatus::AccessDenied);
    let _ = shell.refresh_pane_from_snapshot(0, &path);
    assert!(shell.panes[0].file_list.items().is_empty());
}

#[test]
fn a_repeated_search_keeps_its_rows_and_the_selection() {
    let mut shell = shell_with_local_search(true);
    shell
        .workspace
        .start_at(NavigationLocation::from_path(r"C:\Root".to_owned()));
    shell.settings.default_search_scope = "Current Folder + Subfolders".to_owned();
    let settle = |shell: &mut WindowShell| {
        // The engine's refusal is posted to a window, which this shell does not have.
        let ctx = shell.panes[0].active_search.clone().expect("search");
        shell.submit_local_fallback_search(0, ctx);
        crate::worker_lane::test_support::wait_for("search", || {
            poll_worker_delivery(shell);
            !shell.panes[0].search_state.searching
        });
    };
    let rows = |shell: &WindowShell| shell.panes[0].active_search.as_ref().unwrap().rows;
    search(&mut shell, "hit");
    // Repeated before the first answer is complete: its parts are shown as they arrive.
    shell.sync_ui_to_active_context_with_mode(true, true);
    assert_eq!(rows(&shell), SearchRows::Extend);
    settle(&mut shell);
    let hit = r"C:\Root\child\hit.txt";
    shell.panes[0].file_list.select_by_path(hit, true);

    // Any finished file operation repeats the search.
    shell.sync_ui_to_active_context_with_mode(true, true);
    assert_eq!(shell.panes[0].file_list.items().len(), 1, "not blank");
    assert_eq!(rows(&shell), SearchRows::Hold);
    settle(&mut shell);
    assert_eq!(shell.panes[0].file_list.selected_paths(), [hit]);

    // The quick filter of the folder may have replaced the old rows already.
    shell.sync_ui_to_active_context_with_mode(true, true);
    assert!(!shell.panes[0].search_rows_are_new);
    shell.panes[0].search_rows_are_new = true;
    shell.fail_pane_search(0, "failed");
    assert_eq!(shell.panes[0].file_list.items().len(), 1);

    // Without an answer the old rows do not stay, as if they were one.
    shell.sync_ui_to_active_context_with_mode(true, true);
    shell.fail_pane_search(0, "failed");
    assert!(shell.panes[0].file_list.items().is_empty());

    // A new query starts afresh.
    search(&mut shell, "hi");
    assert!(shell.panes[0].file_list.items().is_empty());
    settle(&mut shell);
    assert!(shell.panes[0].file_list.selected_paths().is_empty());
}

#[test]
fn a_drive_that_is_plugged_in_or_removed_updates_the_window() {
    with_window(|shell| {
        let hwnd = shell.hwnd;
        for event in [DBT_DEVICEARRIVAL, DBT_DEVICEREMOVECOMPLETE] {
            shell.drives.clear();
            shell.sidebar.set_drives(Vec::new());
            let _ = shell.handle_message(hwnd, WM_DEVICECHANGE, WPARAM(event as usize), LPARAM(0));
            // SAFETY: Asking whether the timer of this live window runs, which stops it.
            unsafe { KillTimer(Some(hwnd), K_TIMER_DRIVES_CHANGED) }.expect("refresh scheduled");
            let timer = WPARAM(K_TIMER_DRIVES_CHANGED);
            shell.handle_message(hwnd, WM_TIMER, timer, LPARAM(0));
            assert!(!shell.drives.is_empty());
            assert_eq!(shell.sidebar.drives().len(), shell.drives.len());
        }
    });
}

fn file_rows(folder: &str, names: &[&str]) -> Vec<ExplorerFileItem> {
    names
        .iter()
        .map(|name| ExplorerFileItem {
            name: (*name).to_owned(),
            full_path: format!(r"{folder}\{name}"),
            ..Default::default()
        })
        .collect()
}

#[test]
fn going_somewhere_in_one_pane_leaves_the_other_one_alone() {
    let tmp = TempDir::new().expect("tempdir");
    let folder = tmp.path().to_string_lossy().into_owned();
    let mut shell = new_headless_shell_for_uia_test();
    shell.workspace.navigate_path(&folder);
    shell.workspace.enable_dual_pane();
    shell.workspace.activate_pane(1);
    shell.workspace.navigate_path(&folder);
    shell.sync_ui_to_active_context(true);

    let rows = file_rows(&folder, &["a.txt", "b.txt"]);
    shell.panes[1].file_list.set_items(rows, false);
    shell.panes[1]
        .file_list
        .select_when_listed(&format!(r"{folder}\b.txt"));
    let epoch = shell.panes[1].pane_epoch;
    shell.workspace.activate_pane(0);
    for place in ["This PC", "Home", folder.as_str()] {
        shell.execute_action(ShellAction::NavigatePath(place.to_owned()));
        assert_eq!(shell.panes[1].file_list.selected_items().len(), 1);
        assert_eq!(shell.panes[1].pane_epoch, epoch, "{place}");
    }

    // A search there goes on as well.
    shell.workspace.activate_pane(1);
    search(&mut shell, "report");
    shell.workspace.activate_pane(0);
    shell.execute_action(ShellAction::NavigatePath("This PC".to_owned()));
    assert_eq!(shell.panes[1].search_state.query, "report");

    // The rows of a search that ends are not those of the folder.
    shell.clear_all_searches();
    assert_eq!(shell.panes[1].shown_location, None);
    shell.sync_ui_to_active_context(true);
    assert_ne!(shell.panes[1].shown_location, None);
}

#[test]
fn enter_does_not_open_a_row_from_before_the_search() {
    let mut shell = new_headless_shell_for_uia_test();
    let rows = file_rows(r"C:\Work", &["old"])
        .into_iter()
        .map(|item| ExplorerFileItem {
            is_directory: true,
            ..item
        });
    let rows: Vec<_> = rows.collect();
    let before = location_of(shell.workspace.active_context());
    let pane = &mut shell.panes[0];
    pane.file_list.set_items(rows.clone(), false);
    pane.search_state.active = true;
    pane.search_state.searching = true;
    pane.replacements_before_query = Some(pane.file_list.replacement_count());
    shell.on_search_submit();
    assert_eq!(location_of(shell.workspace.active_context()), before);

    // The answer, which may well have the same rows.
    shell.panes[0].file_list.set_items(rows, false);
    shell.on_search_submit();
    assert_eq!(
        location_of(shell.workspace.active_context()).path(),
        r"C:\Work\old"
    );
}

#[test]
fn a_new_item_is_selected_where_its_folder_is_shown() {
    let mut shell = new_headless_shell_for_uia_test();
    shell.workspace.navigate_path(r"C:\Left");
    shell.workspace.enable_dual_pane();
    shell.workspace.activate_pane(1);
    shell.workspace.navigate_path(r"C:\Right");
    for (pane, folder) in [(0, r"C:\Left"), (1, r"C:\Right")] {
        let rows = file_rows(folder, &["old.txt", "new.txt"]);
        shell.panes[pane].file_list.set_items(rows, false);
    }
    shell.select_new_item(r"C:\Left\new.txt");
    shell.select_new_item(r"C:\Elsewhere\new.txt");
    assert_eq!(shell.panes[0].file_list.selected_items().len(), 1);
    assert!(shell.panes[1].file_list.selected_items().is_empty());
}

#[test]
fn a_middle_click_on_a_storage_view_opens_that_view() {
    let mut shell = new_headless_shell_for_uia_test();
    shell.wire_callbacks();
    let open = shell.sidebar.on_open_in_new_tab.take().expect("callback");
    for (kind, view) in [
        (SidebarItemKind::DiskMap, ExplorerViewKind::DiskMap),
        (
            SidebarItemKind::StorageAnalysis,
            ExplorerViewKind::StorageAnalysis,
        ),
    ] {
        open(&crate::shell::explorer_sidebar::SidebarItem {
            kind,
            ..Default::default()
        });
        shell.drain_actions();
        assert_eq!(current_view(&shell), view);
    }
}

#[test]
fn a_search_ended_by_emptying_the_box_leaves_the_pane_as_one_that_shows_its_folder() {
    let tmp = TempDir::new().expect("tempdir");
    let folder = tmp.path().to_string_lossy().into_owned();
    let mut shell = new_headless_shell_for_uia_test();
    shell.workspace.navigate_path(&folder);
    shell.workspace.enable_dual_pane();
    shell.workspace.activate_pane(1);
    shell.workspace.navigate_path(&folder);
    shell.sync_ui_to_active_context(true);
    search(&mut shell, "report");
    shell.on_search_query_changed("");
    search(&mut shell, "again");
    shell.workspace.activate_pane(0);
    shell.execute_action(ShellAction::NavigatePath("This PC".to_owned()));
    assert_eq!(shell.panes[1].search_state.query, "again");
}

#[test]
fn storage_views_show_the_place_of_the_active_pane_after_a_refresh() {
    let (one, two) = (
        TempDir::new().expect("tempdir"),
        TempDir::new().expect("tempdir"),
    );
    let mut shell = new_headless_shell_for_uia_test();
    shell.workspace.enable_dual_pane();
    for (pane, dir) in [(1, &two), (0, &one)] {
        shell.workspace.activate_pane(pane);
        shell
            .workspace
            .navigate_path(dir.path().to_string_lossy().into_owned());
        shell.execute_command_id("tools.disk_map");
    }
    let shown = shell.displayed_storage_scope.clone();
    assert!(!shown.is_empty());
    shell.sync_ui_to_active_context_with_mode(true, true);
    assert_eq!(shell.displayed_storage_scope, shown);
    shell.invalidate_all_pane_async_work();
    shell.sync_ui_to_active_context(true);
    assert_eq!(shell.displayed_storage_scope, shown);
}

#[test]
fn the_details_follow_the_active_pane() {
    let mut shell = new_headless_shell_for_uia_test();
    shell.workspace.navigate_path(r"C:\Left");
    shell.workspace.enable_dual_pane();
    shell.workspace.activate_pane(1);
    shell.workspace.navigate_path(r"C:\Right");
    shell.workspace.activate_pane(0);
    let rows = file_rows(r"C:\Left", &["a.txt"]);
    shell.panes[0].file_list.set_items(rows, false);
    shell.select_new_item(r"C:\Left\a.txt");
    shell.update_inspector_selection();
    assert!(shell.inspector.shows_an_item());
    shell.workspace.activate_pane(1);
    shell.on_active_pane_changed();
    assert!(!shell.inspector.shows_an_item());
}
