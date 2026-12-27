//! Regression test for quadratic `O(N^2)` UTF-8 re-validation in `JsonReader::read_string`.

use std::time::{Duration, Instant};

use ff_protocol::settings::{K_MAX_SETTINGS_BYTES, Settings, parse_settings_bytes};

#[test]
fn settings_long_string_parses_in_linear_time() {
    let prefix = br#"{"navigation":{"startupLocation":""#;
    let suffix = br#""}}"#;
    let target_bytes = K_MAX_SETTINGS_BYTES / 2; // 512 KiB (well within 1 MiB limit)
    let fill_len = target_bytes - prefix.len() - suffix.len();

    let mut payload = Vec::with_capacity(target_bytes);
    payload.extend_from_slice(prefix);
    payload.resize(prefix.len() + fill_len, b'a');
    payload.extend_from_slice(suffix);

    let start = Instant::now();
    let (settings, root_valid, invalid_section) =
        parse_settings_bytes(&payload, Settings::default());
    let elapsed = start.elapsed();

    assert!(root_valid);
    assert!(!invalid_section);
    assert_eq!(settings.startup_location.len(), fill_len);
    assert!(
        elapsed < Duration::from_millis(250),
        "512 KiB settings string parse took {elapsed:?} (expected linear-time < 250ms; O(N^2) std::str::from_utf8 tail rescan in JsonReader::read_string)"
    );
}
