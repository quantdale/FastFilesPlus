//! Searches, tabs, panes and settings as the user moves around (S5-S7, S10-S12).

use super::*;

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
