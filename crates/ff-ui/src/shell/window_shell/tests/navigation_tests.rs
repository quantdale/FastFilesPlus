//! Searches, tabs, panes and settings as the user moves around (S5-S7, S10-S12).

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
