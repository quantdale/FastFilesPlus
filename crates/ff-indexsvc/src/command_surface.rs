//! Closed post-handshake client command surface and wall-clock revalidation gate.

use std::time::{Duration, Instant};

use ff_protocol::commands::MessageType;

/// Closed allowlist of client requests accepted after a successful `Handshake`.
/// Any other message type (reply-only, second `Handshake`, or unknown) closes
/// the connection before any work runs.
#[must_use]
pub fn is_allowed_client_request(raw_message_type: u16) -> bool {
    matches!(
        MessageType::from_u16(raw_message_type),
        Some(
            MessageType::EnumerateVolumes
                | MessageType::StartVolumeScan
                | MessageType::StopVolumeScan
                | MessageType::OpenUsnJournal
                | MessageType::CloseUsnJournal
                | MessageType::Heartbeat
        )
    )
}

/// Pure wall-clock revalidation predicate (closed interval: exact boundary is stale).
#[must_use]
pub fn should_revalidate(now: Instant, last_revalidated: Instant, interval: Duration) -> bool {
    now.saturating_duration_since(last_revalidated) >= interval
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_allowlist_accepts_only_post_handshake_requests() {
        let mut allowed = Vec::new();
        for raw in 0u16..=64 {
            if is_allowed_client_request(raw) {
                allowed.push(raw);
            }
        }
        assert_eq!(allowed, vec![5, 7, 8, 9, 10, 12]);
        assert!(!is_allowed_client_request(1)); // Handshake
        assert!(!is_allowed_client_request(11)); // Gap
        assert!(!is_allowed_client_request(14)); // Reply-only
        assert!(!is_allowed_client_request(u16::MAX));
    }

    #[test]
    fn wall_clock_revalidation_uses_closed_interval() {
        let start = Instant::now();
        let interval = Duration::from_secs(20);
        assert!(!should_revalidate(start, start, interval));
        assert!(!should_revalidate(
            start + Duration::from_millis(19_999),
            start,
            interval
        ));
        assert!(should_revalidate(start + interval, start, interval));
    }
}
