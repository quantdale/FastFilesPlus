//! Process-wide opt-in to the signed-in user's live FastFiles state.
//!
//! Until a program calls [`enable`], the default settings, session and log paths do not
//! resolve, and the UI neither contacts nor launches the session engine. Only `main`
//! functions call it, so tests cannot reach a real profile by accident.

use std::sync::atomic::{AtomicBool, Ordering};

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Lets this process use the user's live state. Call it early in `main`, never in a test.
pub fn enable() {
    ENABLED.store(true, Ordering::Release);
}

#[must_use]
pub fn is_enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

#[cfg(test)]
mod tests {
    use crate::{diagnostics, settings};

    #[test]
    fn default_paths_do_not_resolve_until_a_program_opts_in() {
        assert!(!super::is_enabled());
        assert_eq!(settings::settings_path(), None);
        assert_eq!(settings::shortcut_settings_path(), None);
        assert_eq!(settings::workspace_path(), None);
        assert_eq!(settings::logs_directory(), None);
        assert_eq!(diagnostics::diagnostic_log_path(), None);
    }
}
