//! Mouse gestures that leave the window or are cut short (S13), and fast clicks (V12).

use windows::Win32::UI::Input::KeyboardAndMouse::GetCapture;

use super::*;

fn lparam_at(shell: &WindowShell, x: f32, y: f32) -> LPARAM {
    let scale = shell.renderer.dpi_scale().max(1.0);
    let at = |v: f32| (v * scale).round() as isize & 0xFFFF;
    LPARAM(at(x) | (at(y) << 16))
}

fn mouse(shell: &mut WindowShell, message: u32, x: f32, y: f32) {
    let (hwnd, point) = (shell.hwnd, lparam_at(shell, x, y));
    shell.handle_message(hwnd, message, WPARAM(0), point);
}

fn holds_capture(shell: &WindowShell) -> bool {
    // SAFETY: Querying the capture window of this thread.
    unsafe { GetCapture() == shell.hwnd }
}

/// Another window takes the mouse, as a dialog, a menu or Alt+Tab does.
fn lose_capture() {
    // SAFETY: Releasing the capture of this thread.
    unsafe { ReleaseCapture() }.expect("release");
}

fn show_two_rows(shell: &mut WindowShell) {
    let rows = ["a.txt", "b.txt"]
        .map(|name| ExplorerFileItem {
            name: name.to_owned(),
            full_path: format!(r"C:\Work\{name}"),
            ..Default::default()
        })
        .to_vec();
    shell.panes[0].file_list.set_items(rows, false);
}

/// A point on the first row of the list and one on the empty area below the rows.
fn row_and_empty_point(shell: &WindowShell) -> ((f32, f32), (f32, f32)) {
    let rect = shell.left_pane_rect;
    let x = rect.left + 80.0;
    let row_y = (rect.top as i32..rect.bottom as i32)
        .map(|y| y as f32 + 4.0)
        .find(|y| shell.panes[0].file_list.hit_test_item(x, *y, rect) == Some(0))
        .expect("first row");
    ((x, row_y), (x, rect.bottom - 30.0))
}

#[test]
fn a_drag_keeps_the_mouse_until_the_button_is_released() {
    with_window(|shell| {
        shell.recompute_layout();
        show_two_rows(shell);
        let (row, empty) = row_and_empty_point(shell);
        for (what, (x, y)) in [("selection frame", empty), ("file", row)] {
            mouse(shell, WM_LBUTTONDOWN, x, y);
            assert!(holds_capture(shell), "{what}");
            mouse(shell, WM_LBUTTONUP, x, y);
            assert!(!holds_capture(shell), "{what}");
        }

        shell
            .workspace
            .navigate_path(format!(r"{K_SPECIAL_DISK_MAP_PREFIX}C:\Scan"));
        shell.recompute_layout();
        let content = shell.current_rects.content;
        let x = (content.left + content.right) * 0.5;
        let dragged = (content.top as i32..content.bottom as i32).any(|y| {
            mouse(shell, WM_LBUTTONDOWN, x, y as f32);
            let dragging = shell.disk_map.is_capturing_pointer();
            assert!(holds_capture(shell) || !dragging, "at {y}");
            mouse(shell, WM_LBUTTONUP, x, y as f32);
            dragging
        });
        assert!(dragged, "the splitter of the disk map was not found");
    });
}

#[test]
fn a_drag_that_loses_the_mouse_ends_without_a_click() {
    with_window(|shell| {
        shell.recompute_layout();
        let splitter = shell.sidebar_splitter_rect;
        let (x, y) = (
            (splitter.left + splitter.right) * 0.5,
            (splitter.top + splitter.bottom) * 0.5,
        );
        mouse(shell, WM_LBUTTONDOWN, x, y);
        assert!(shell.splitter_dragging.is_some());
        lose_capture();
        assert!(shell.splitter_dragging.is_none());

        show_two_rows(shell);
        let ((x, y), _) = row_and_empty_point(shell);
        shell.panes[0].file_list.select_all();
        mouse(shell, WM_LBUTTONDOWN, x, y);
        lose_capture();
        assert_eq!(shell.panes[0].file_list.selected_count(), 2);
        assert!(!shell.panes[0].file_list.is_capturing_pointer());

        // A complete click on one of the selected rows still selects it alone.
        mouse(shell, WM_LBUTTONDOWN, x, y);
        mouse(shell, WM_LBUTTONUP, x, y);
        assert_eq!(shell.panes[0].file_list.selected_count(), 1);
    });
}

/// Windows reports the second of two quick presses as a double-click.
#[test]
fn quick_clicks_on_a_toolbar_button_all_count() {
    with_window(|shell| {
        let up = shell.chrome.up_button_for_test();
        shell.workspace.navigate_path(r"C:\Work\one\two\three");
        for message in [WM_LBUTTONDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN] {
            mouse(shell, message, up.0, up.1);
            mouse(shell, WM_LBUTTONUP, up.0, up.1);
        }
        assert_eq!(
            location_of(shell.workspace.active_context()).path(),
            r"C:\Work"
        );
    });
}

/// Windows reports the second of two quick presses as a double-click wherever it lands.
#[test]
fn a_double_click_that_opens_nothing_is_a_second_press() {
    with_window(|shell| {
        shell.recompute_layout();
        show_two_rows(shell);
        let ((x, y), _) = row_and_empty_point(shell);
        // The first press was on a row that a refresh has taken away.
        mouse(shell, WM_LBUTTONDBLCLK, x, y);
        assert_eq!(
            shell.panes[0].file_list.selected_paths(),
            [r"C:\Work\a.txt"]
        );
        mouse(shell, WM_LBUTTONUP, x, y);
        assert!(!holds_capture(shell));
    });
}

#[test]
fn clicks_outside_the_panes_change_neither_pane_nor_selection() {
    with_window(|shell| {
        shell.workspace.enable_dual_pane();
        shell.workspace.activate_pane(1);
        shell.focus_active_list();
        shell.recompute_layout();
        show_two_rows(shell);
        shell.panes[0]
            .file_list
            .select_when_listed(r"C:\Work\a.txt");
        let window = shell.current_rects.window;
        let sidebar = shell.current_rects.sidebar;
        let below = (window.right * 0.5, window.bottom - 3.0);
        let beside = ((sidebar.left + sidebar.right) * 0.5, sidebar.bottom - 3.0);
        let menus = std::rc::Rc::new(std::cell::Cell::new(0));
        let opened = std::rc::Rc::clone(&menus);
        shell.panes[0].file_list.callbacks.on_context_menu =
            Some(Box::new(move |_, _| opened.set(opened.get() + 1)));
        for (x, y) in [below, beside] {
            for message in [WM_LBUTTONDOWN, WM_LBUTTONUP, WM_RBUTTONDOWN, WM_RBUTTONUP] {
                mouse(shell, message, x, y);
            }
            assert_eq!(menus.get(), 0, "no menu for the file selected on the left");
            assert_eq!(shell.workspace.active_pane_index(), 1, "{x} {y}");
            assert_eq!(shell.panes[0].file_list.selected_items().len(), 1);
            assert_eq!(shell.focus_region, FocusRegion::SplitRightView);
        }
    });
}
