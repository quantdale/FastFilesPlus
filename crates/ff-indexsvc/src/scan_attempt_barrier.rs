//! Scan-attempt ordering barrier (`ScanAttemptStarted`) decision helper.

/// Decision returned after evaluating the `ScanAttemptStarted` barrier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanAttemptBarrierDecision {
    Proceed,
    TearDown,
}

/// Emits the `ScanAttemptStarted` barrier only when `supports_barrier` is true.
pub fn apply_scan_attempt_barrier<F>(
    supports_barrier: bool,
    write_barrier: F,
) -> ScanAttemptBarrierDecision
where
    F: FnOnce() -> bool,
{
    if !supports_barrier {
        return ScanAttemptBarrierDecision::Proceed;
    }
    if write_barrier() {
        ScanAttemptBarrierDecision::Proceed
    } else {
        ScanAttemptBarrierDecision::TearDown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn barrier_decisions_for_capability_and_write_result() {
        let mut invoked = false;
        assert_eq!(
            apply_scan_attempt_barrier(false, || {
                invoked = true;
                false
            }),
            ScanAttemptBarrierDecision::Proceed
        );
        assert!(!invoked);

        assert_eq!(
            apply_scan_attempt_barrier(true, || true),
            ScanAttemptBarrierDecision::Proceed
        );
        assert_eq!(
            apply_scan_attempt_barrier(true, || false),
            ScanAttemptBarrierDecision::TearDown
        );
    }
}
