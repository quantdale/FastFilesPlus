//! Wire protocol version and capability gates (independent of product version).

/// Wire protocol version exchanged during `Handshake` / `HandshakeAck`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProtocolVersion {
    pub major: u16,
    pub minor: u16,
}

impl ProtocolVersion {
    pub const WIRE_SIZE: usize = 4;

    #[must_use]
    pub const fn new(major: u16, minor: u16) -> Self {
        Self { major, minor }
    }

    #[must_use]
    pub const fn from_le_bytes(bytes: [u8; Self::WIRE_SIZE]) -> Self {
        Self {
            major: u16::from_le_bytes([bytes[0], bytes[1]]),
            minor: u16::from_le_bytes([bytes[2], bytes[3]]),
        }
    }

    #[must_use]
    pub const fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        let maj = self.major.to_le_bytes();
        let min = self.minor.to_le_bytes();
        [maj[0], maj[1], min[0], min[1]]
    }

    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let arr: [u8; Self::WIRE_SIZE] = bytes.try_into().ok()?;
        Some(Self::from_le_bytes(arr))
    }
}

/// Wire protocol version implemented by this build (`2.3`).
pub const K_CURRENT_PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion { major: 2, minor: 3 };

/// Major must match or be exactly one behind `local.major` (checked addition avoids `u16::MAX` wrap).
#[must_use]
pub const fn is_version_compatible(local: ProtocolVersion, peer: ProtocolVersion) -> bool {
    if peer.major == local.major {
        return true;
    }
    matches!(peer.major.checked_add(1), Some(next) if next == local.major)
}

/// True when negotiated version `v >= {2, 1}` (supports `ScanRecordBatchV2` and `JournalRecordBatchV3`).
#[must_use]
pub const fn supports_allocated_size(v: ProtocolVersion) -> bool {
    v.major > 2 || (v.major == 2 && v.minor >= 1)
}

/// True when negotiated version `v >= {2, 2}` (supports `ScanFailed` terminal).
#[must_use]
pub const fn supports_scan_failed(v: ProtocolVersion) -> bool {
    v.major > 2 || (v.major == 2 && v.minor >= 2)
}

/// True when negotiated version `v >= {2, 3}` (supports `ScanAttemptStarted` ordering barrier).
#[must_use]
pub const fn supports_scan_attempt_started(v: ProtocolVersion) -> bool {
    v.major > 2 || (v.major == 2 && v.minor >= 3)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compatibility_and_capability_gates() {
        assert!(is_version_compatible(
            ProtocolVersion::new(2, 3),
            ProtocolVersion::new(2, 0)
        ));
        assert!(is_version_compatible(
            ProtocolVersion::new(2, 3),
            ProtocolVersion::new(2, 99)
        ));
        assert!(is_version_compatible(
            ProtocolVersion::new(2, 3),
            ProtocolVersion::new(1, 0)
        ));
        assert!(is_version_compatible(
            ProtocolVersion::new(2, 3),
            ProtocolVersion::new(1, 9)
        ));
        assert!(!is_version_compatible(
            ProtocolVersion::new(3, 0),
            ProtocolVersion::new(1, 0)
        ));
        assert!(!is_version_compatible(
            ProtocolVersion::new(2, 3),
            ProtocolVersion::new(3, 0)
        ));
        assert!(!is_version_compatible(
            ProtocolVersion::new(0, 0),
            ProtocolVersion::new(u16::MAX, 0)
        ));

        assert!(!supports_allocated_size(ProtocolVersion::new(1, 9)));
        assert!(!supports_allocated_size(ProtocolVersion::new(2, 0)));
        assert!(supports_allocated_size(ProtocolVersion::new(2, 1)));
        assert!(supports_allocated_size(ProtocolVersion::new(3, 0)));

        assert!(!supports_scan_failed(ProtocolVersion::new(2, 1)));
        assert!(supports_scan_failed(ProtocolVersion::new(2, 2)));
        assert!(supports_scan_failed(ProtocolVersion::new(2, 3)));

        assert!(!supports_scan_attempt_started(ProtocolVersion::new(2, 2)));
        assert!(supports_scan_attempt_started(ProtocolVersion::new(2, 3)));
        assert!(supports_scan_attempt_started(ProtocolVersion::new(3, 0)));
    }
}
