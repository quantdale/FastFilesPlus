//! Keeps pinned folders, recent folders, open tabs and the window position between runs.
//!
//! Nothing is read or written until the program names the file with [`enable`], so windows
//! created by tests never touch a real profile.

use std::io::ErrorKind;
use std::sync::OnceLock;

use ff_protocol::settings::write_document_atomically;
use ff_ui_core::navigation::{
    NavigationWorkspace, WorkspaceLoadStatus, WorkspaceState, deserialize_state, serialize_state,
};

static SESSION_FILE: OnceLock<String> = OnceLock::new();

/// Turns session saving on for every window of this process. Only the first call counts.
pub fn enable(path: String) {
    let _ = SESSION_FILE.set(path);
}

pub(crate) fn session_file() -> Option<&'static str> {
    SESSION_FILE.get().map(String::as_str)
}

/// What a save may change in the file, which other windows share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SaveScope {
    /// Pinned and recent folders; the saved tabs and window position stay as they are.
    Shared,
    /// As `Shared`, and forgets every recent folder.
    RecentsCleared,
    /// The last window is closing: its tabs and position are the session to restore.
    Closing,
}

fn read_state(path: &str) -> Option<(WorkspaceState, String)> {
    let document = std::fs::read_to_string(path).ok()?;
    Some((deserialize_state(&document)?, document))
}

pub(crate) fn load(path: &str, default_dir: &str) -> NavigationWorkspace {
    let (state, status, document) = match std::fs::read_to_string(path) {
        Ok(document) => match deserialize_state(&document) {
            Some(state) => (Some(state), WorkspaceLoadStatus::Ok, document),
            None => (None, set_aside(path), String::new()),
        },
        Err(e) if e.kind() == ErrorKind::NotFound => {
            (None, WorkspaceLoadStatus::Missing, String::new())
        }
        Err(e) if e.kind() == ErrorKind::InvalidData => (None, set_aside(path), String::new()),
        Err(_) => (None, WorkspaceLoadStatus::Failed, String::new()),
    };
    NavigationWorkspace::with_loaded_state(default_dir, state, status, document)
}

/// Keeps a file that cannot be understood instead of overwriting it.
fn set_aside(path: &str) -> WorkspaceLoadStatus {
    if std::fs::rename(path, format!("{path}.unreadable")).is_ok() {
        WorkspaceLoadStatus::Missing
    } else {
        WorkspaceLoadStatus::Failed
    }
}

/// Returns `false` only when there was something to save and it could not be written.
pub(crate) fn save(path: &str, workspace: &mut NavigationWorkspace, scope: SaveScope) -> bool {
    let on_disk = read_state(path);
    let Some(mut next) =
        workspace.prepare_flush_state(on_disk.as_ref().map(|(state, doc)| (state, doc.as_str())))
    else {
        return true;
    };
    match scope {
        SaveScope::Closing => {
            // Merging would bring back tabs that another window closed or left long ago.
            next.open_tabs = workspace.state().open_tabs.clone();
            next.saved_active_tab = workspace.state().saved_active_tab;
        }
        SaveScope::Shared | SaveScope::RecentsCleared => {
            if let Some((disk, _)) = on_disk {
                next.open_tabs = disk.open_tabs;
                next.saved_active_tab = disk.saved_active_tab;
                next.last_location = disk.last_location;
                next.last_location_is_home = disk.last_location_is_home;
                next.has_window_rect = disk.has_window_rect;
                next.window_left = disk.window_left;
                next.window_top = disk.window_top;
                next.window_width = disk.window_width;
                next.window_height = disk.window_height;
                next.window_maximized = disk.window_maximized;
            }
            if scope == SaveScope::RecentsCleared {
                next.recent_folders.clear();
            }
        }
    }
    let document = serialize_state(&next);
    if !write_document_atomically(path, &document) {
        return false;
    }
    workspace.mark_flushed(&next, document);
    true
}

/// Takes over what another window saved, so this one does not write its older copy back.
pub(crate) fn adopt_shared(path: &str, workspace: &mut NavigationWorkspace, recents_cleared: bool) {
    if let Some((disk, _)) = read_state(path) {
        workspace.state_mut().bookmarks = disk.bookmarks;
    }
    if recents_cleared {
        workspace.state_mut().recent_folders.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ff_ui_core::navigation::NavigationLocation;

    fn file_in(dir: &tempfile::TempDir) -> String {
        dir.path()
            .join("workspace.json")
            .to_string_lossy()
            .into_owned()
    }

    fn close(path: &str, ws: &mut NavigationWorkspace) {
        ws.capture_open_tabs_for_persistence();
        ws.set_window_geometry(10, 20, 900, 700, true);
        assert!(save(path, ws, SaveScope::Closing));
    }

    fn pins(ws: &NavigationWorkspace) -> Vec<&str> {
        let bookmarks = &ws.state().bookmarks;
        bookmarks.iter().map(|b| b.path.as_str()).collect()
    }

    #[test]
    fn pins_recents_tabs_and_position_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = file_in(&dir);
        let mut ws = load(&path, r"C:\");
        ws.start_at(NavigationLocation::from_path(r"C:\Work"));
        ws.open_path_tab(r"D:\Photos");
        ws.add_bookmark(r"C:\Work", "Work");
        close(&path, &mut ws);

        let mut next = load(&path, r"C:\");
        assert!(next.restore_open_tabs_from_state());
        assert_eq!(next.tab_count(), 2);
        assert_eq!(next.active_context().current_path, r"D:\Photos");
        assert_eq!(pins(&next), [r"C:\Work"]);
        assert_eq!(next.recent_folders_for_home(5), [r"C:\Work"]);
        let st = next.state();
        assert!(st.has_window_rect && st.window_maximized);
        assert_eq!((st.window_left, st.window_width), (10, 900));
    }

    #[test]
    fn a_pin_saved_by_one_window_survives_the_other_and_keeps_the_saved_tabs() {
        let dir = tempfile::tempdir().unwrap();
        let path = file_in(&dir);
        let mut first = load(&path, r"C:\Session");
        close(&path, &mut first);

        let mut a = load(&path, r"C:\A");
        let mut b = load(&path, r"C:\B");
        a.add_bookmark(r"C:\PinA", "PinA");
        assert!(save(&path, &mut a, SaveScope::Shared));
        b.add_bookmark(r"C:\PinB", "PinB");
        assert!(save(&path, &mut b, SaveScope::Shared));

        let mut seen = load(&path, r"C:\");
        assert_eq!(pins(&seen).len(), 2);
        assert!(seen.restore_open_tabs_from_state());
        assert_eq!(seen.active_context().current_path, r"C:\Session");

        // Removing a pin in one window must not be undone when the other one closes.
        adopt_shared(&path, &mut a, false);
        assert!(a.remove_bookmark(0));
        assert!(save(&path, &mut a, SaveScope::Shared));
        adopt_shared(&path, &mut b, false);
        close(&path, &mut b);
        let after = load(&path, r"C:\");
        assert_eq!(pins(&after).len(), 1);
        assert_eq!(
            after.state().open_tabs.len(),
            1,
            "only the last window's tabs"
        );
    }

    #[test]
    fn cleared_recent_folders_stay_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let path = file_in(&dir);
        let mut a = load(&path, r"C:\");
        a.navigate_path(r"C:\Private");
        close(&path, &mut a);
        let mut b = load(&path, r"C:\");
        assert_eq!(b.recent_folders_for_home(5).len(), 1);

        a.clear_recent_folders();
        assert!(save(&path, &mut a, SaveScope::RecentsCleared));
        adopt_shared(&path, &mut b, true);
        close(&path, &mut b);
        assert!(load(&path, r"C:\").recent_folders_for_home(5).is_empty());
    }

    #[test]
    fn an_unreadable_file_is_kept_and_does_not_block_saving() {
        for content in [&b"{ broken"[..], &[0xFF, 0xFE, 0x00][..]] {
            let dir = tempfile::tempdir().unwrap();
            let path = file_in(&dir);
            std::fs::write(&path, content).unwrap();
            let mut ws = load(&path, r"C:\Start");
            assert_eq!(ws.active_context().current_path, r"C:\Start");
            assert_eq!(
                std::fs::read(format!("{path}.unreadable")).unwrap(),
                content
            );
            close(&path, &mut ws);
            assert!(read_state(&path).is_some());
        }
    }

    #[test]
    fn a_failed_write_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing").join("workspace.json");
        let path = path.to_string_lossy().into_owned();
        let mut ws = load(&path, r"C:\");
        ws.add_bookmark(r"C:\Work", "Work");
        assert!(!save(&path, &mut ws, SaveScope::Shared));
    }
}
