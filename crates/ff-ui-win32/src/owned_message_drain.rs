//! Drains `WM_APP_*` payloads on `WM_DESTROY` while preserving `WM_QUIT` (`OwnedMessageDrain.h`).

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    MSG, PM_REMOVE, PeekMessageW, PostQuitMessage, WM_QUIT,
};

/// Drains queued messages matching `message_id` for `window` during teardown,
/// invoking `dispose` for each removed message.
///
/// `PeekMessageW` returns `WM_QUIT` even when a message-ID filter range is
/// specified; this helper records any encountered `WM_QUIT` and re-posts it
/// via `PostQuitMessage` *after* the drain completes so quit requests are
/// never dropped or interpreted as a payload.
pub fn drain_owned_messages_on_destroy<F>(window: HWND, message_id: u32, mut dispose: F)
where
    F: FnMut(&MSG),
{
    drain_owned_messages_range(window, message_id, message_id, |msg| dispose(msg));
}

/// Drains queued messages in `[min_message_id, max_message_id]` for `window`
/// while preserving and re-posting any `WM_QUIT` observed during the drain.
pub fn drain_owned_messages_range<F>(
    window: HWND,
    min_message_id: u32,
    max_message_id: u32,
    mut dispose: F,
) where
    F: FnMut(&MSG),
{
    let mut quit_seen = false;
    let mut exit_code: i32 = 0;
    let mut pending = MSG::default();
    let target = if window.0.is_null() {
        None
    } else {
        Some(window)
    };

    loop {
        // SAFETY: `pending` is valid stack storage and `PM_REMOVE` dequeues matching messages.
        let got = unsafe {
            PeekMessageW(
                &mut pending,
                target,
                min_message_id,
                max_message_id,
                PM_REMOVE,
            )
            .as_bool()
        };
        if !got {
            break;
        }
        if pending.message == WM_QUIT {
            quit_seen = true;
            exit_code = pending.wParam.0 as i32;
        } else if pending.message >= min_message_id && pending.message <= max_message_id {
            dispose(&pending);
        }
    }

    if quit_seen {
        // SAFETY: Re-posts the preserved quit code after draining owned messages.
        unsafe {
            PostQuitMessage(exit_code);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

    #[test]
    fn drains_app_messages_while_preserving_wm_quit() {
        let msg_id = WM_APP + 80;
        // Run on a dedicated thread so `PostQuitMessage` doesn't pollute other tests.
        let handle = std::thread::spawn(move || {
            // SAFETY: Posting thread messages (`HWND(null)`) and draining them on the same thread.
            unsafe {
                let mut msg = MSG::default();
                // Force creation of the thread's message queue before posting.
                let _ = PeekMessageW(
                    &mut msg,
                    None,
                    0,
                    0,
                    windows::Win32::UI::WindowsAndMessaging::PM_NOREMOVE,
                );

                let p1 = Box::into_raw(Box::new(111usize));
                let p2 = Box::into_raw(Box::new(222usize));
                assert!(PostMessageW(None, msg_id, WPARAM(0), LPARAM(p1 as isize)).is_ok());
                PostQuitMessage(42);
                assert!(PostMessageW(None, msg_id, WPARAM(0), LPARAM(p2 as isize)).is_ok());

                let mut drained = Vec::new();
                drain_owned_messages_on_destroy(HWND::default(), msg_id, |m| {
                    let val = Box::from_raw(m.lParam.0 as *mut usize);
                    drained.push(*val);
                });
                assert_eq!(drained, vec![111, 222]);

                // `WM_QUIT` must still be queued with exit code 42!
                let mut quit_msg = MSG::default();
                assert!(PeekMessageW(&mut quit_msg, None, 0, 0, PM_REMOVE).as_bool());
                assert_eq!(quit_msg.message, WM_QUIT);
                assert_eq!(quit_msg.wParam.0, 42);
            }
        });
        handle.join().expect("thread join");
    }
}
