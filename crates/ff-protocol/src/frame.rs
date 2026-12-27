//! Wire frame header, length bounds, and validation for both IPC seams.

use crate::commands::MessageType;
use crate::ui_protocol::UiMessageType;

/// Maximum wire frame size in bytes (1 MiB), including the 8-byte [`FrameHeader`].
pub const K_MAX_FRAME_SIZE: u32 = 1024 * 1024;

/// The only `struct_version` understood by this protocol build.
pub const K_CURRENT_STRUCT_VERSION: u16 = 1;

/// Exact wire size of [`FrameHeader`] in bytes.
pub const FRAME_HEADER_SIZE: usize = 8;

/// 8-byte little-endian frame header prefixed to every message on both pipes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub total_length: u32,
    pub struct_version: u16,
    pub message_type: u16,
}

impl FrameHeader {
    #[must_use]
    pub const fn new(total_length: u32, struct_version: u16, message_type: u16) -> Self {
        Self {
            total_length,
            struct_version,
            message_type,
        }
    }

    #[must_use]
    pub const fn from_le_bytes(bytes: [u8; FRAME_HEADER_SIZE]) -> Self {
        let total_length = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let struct_version = u16::from_le_bytes([bytes[4], bytes[5]]);
        let message_type = u16::from_le_bytes([bytes[6], bytes[7]]);
        Self {
            total_length,
            struct_version,
            message_type,
        }
    }

    #[must_use]
    pub const fn to_le_bytes(self) -> [u8; FRAME_HEADER_SIZE] {
        let len = self.total_length.to_le_bytes();
        let ver = self.struct_version.to_le_bytes();
        let msg = self.message_type.to_le_bytes();
        [
            len[0], len[1], len[2], len[3], ver[0], ver[1], msg[0], msg[1],
        ]
    }

    #[must_use]
    pub fn from_slice(bytes: &[u8]) -> Option<Self> {
        let arr: [u8; FRAME_HEADER_SIZE] = bytes.try_into().ok()?;
        Some(Self::from_le_bytes(arr))
    }

    /// Returns the payload length in bytes iff `total_length` passes
    /// [`is_frame_length_valid`]. Checked in `u64`/`usize` arithmetic before allocation.
    #[must_use]
    pub const fn payload_len(&self) -> Option<usize> {
        if !is_frame_length_valid(self.total_length) {
            return None;
        }
        Some((self.total_length as usize) - FRAME_HEADER_SIZE)
    }
}

/// Result of validating a [`FrameHeader`] on either the service or UI pipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameValidation {
    Valid,
    RejectedOversizedFrame,
    RejectedUnknownMessageType,
    RejectedUnsupportedStructVersion,
}

/// Checks frame length bounds in `u64` arithmetic before any buffer allocation.
#[must_use]
pub const fn is_frame_length_valid(total_length: u32) -> bool {
    let length64 = total_length as u64;
    length64 >= FRAME_HEADER_SIZE as u64 && length64 <= K_MAX_FRAME_SIZE as u64
}

/// Validates a frame header for the `Engine <-> Service` control pipe.
#[must_use]
pub fn validate_frame(header: &FrameHeader) -> FrameValidation {
    if !is_frame_length_valid(header.total_length) {
        return FrameValidation::RejectedOversizedFrame;
    }
    if MessageType::from_u16(header.message_type).is_none() {
        return FrameValidation::RejectedUnknownMessageType;
    }
    if header.struct_version != K_CURRENT_STRUCT_VERSION {
        return FrameValidation::RejectedUnsupportedStructVersion;
    }
    FrameValidation::Valid
}

/// Validates a frame header for the `Engine <-> UI` control pipe.
#[must_use]
pub fn validate_ui_frame(header: &FrameHeader) -> FrameValidation {
    if !is_frame_length_valid(header.total_length) {
        return FrameValidation::RejectedOversizedFrame;
    }
    if UiMessageType::from_u16(header.message_type).is_none() {
        return FrameValidation::RejectedUnknownMessageType;
    }
    if header.struct_version != K_CURRENT_STRUCT_VERSION {
        return FrameValidation::RejectedUnsupportedStructVersion;
    }
    FrameValidation::Valid
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn length_bounds_and_overflow_protection() {
        assert!(!is_frame_length_valid(0));
        assert!(!is_frame_length_valid((FRAME_HEADER_SIZE as u32) - 1));
        assert!(is_frame_length_valid(FRAME_HEADER_SIZE as u32));
        assert!(is_frame_length_valid(K_MAX_FRAME_SIZE));
        assert!(!is_frame_length_valid(K_MAX_FRAME_SIZE + 1));
        assert!(!is_frame_length_valid(u32::MAX));
        assert!(!is_frame_length_valid(u32::MAX - 7));
    }

    #[test]
    fn header_round_trip_and_payload_len() {
        let hdr = FrameHeader::new(1024, K_CURRENT_STRUCT_VERSION, 14);
        let bytes = hdr.to_le_bytes();
        assert_eq!(FrameHeader::from_le_bytes(bytes), hdr);
        assert_eq!(FrameHeader::from_slice(&bytes), Some(hdr));
        assert_eq!(hdr.payload_len(), Some(1024 - FRAME_HEADER_SIZE));
        assert_eq!(FrameHeader::new(7, 1, 1).payload_len(), None);
        assert_eq!(
            FrameHeader::new(K_MAX_FRAME_SIZE + 1, 1, 1).payload_len(),
            None
        );
    }

    #[test]
    fn validation_precedence() {
        let valid = FrameHeader::new(
            FRAME_HEADER_SIZE as u32,
            K_CURRENT_STRUCT_VERSION,
            MessageType::Handshake.to_u16(),
        );
        assert_eq!(validate_frame(&valid), FrameValidation::Valid);

        // Oversized checked before unknown message type or bad struct version.
        let oversized = FrameHeader::new(K_MAX_FRAME_SIZE + 1, 999, 9999);
        assert_eq!(
            validate_frame(&oversized),
            FrameValidation::RejectedOversizedFrame
        );

        // Unknown message types including gap 11.
        for bad_type in [0u16, 11, 24, u16::MAX] {
            let hdr =
                FrameHeader::new(FRAME_HEADER_SIZE as u32, K_CURRENT_STRUCT_VERSION, bad_type);
            assert_eq!(
                validate_frame(&hdr),
                FrameValidation::RejectedUnknownMessageType
            );
        }

        let bad_struct = FrameHeader::new(
            FRAME_HEADER_SIZE as u32,
            K_CURRENT_STRUCT_VERSION + 1,
            MessageType::Heartbeat.to_u16(),
        );
        assert_eq!(
            validate_frame(&bad_struct),
            FrameValidation::RejectedUnsupportedStructVersion
        );
    }
}
