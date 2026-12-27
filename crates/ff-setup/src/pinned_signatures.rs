//! Compile-time Authenticode SHA-1 leaf-certificate thumbprint pins and
//! constant-time comparison helpers.

include!(concat!(env!("OUT_DIR"), "/pinned_signatures.rs"));

/// 20-byte SHA-1 Authenticode leaf certificate digest.
pub type Thumbprint = [u8; 20];

/// Pinned SHA-1 thumbprint for `FastFilesEngine.exe` (all-zero when unconfigured).
pub const ENGINE_THUMBPRINT: Thumbprint = ENGINE_SIGNATURE_THUMBPRINT;

/// Pinned SHA-1 thumbprint for `FastFilesIndexSvc.exe` (all-zero when unconfigured).
pub const INDEX_SVC_THUMBPRINT: Thumbprint = INDEX_SVC_SIGNATURE_THUMBPRINT;

/// True when built with `ff-setup/release-test` for unsigned test artifacts.
pub const IS_RELEASE_TEST_BUILD: bool = cfg!(feature = "release-test");

/// Returns `true` iff `thumbprint` is the all-zero unconfigured placeholder.
pub fn is_placeholder_thumbprint(thumbprint: &Thumbprint) -> bool {
    thumbprint.iter().all(|&b| b == 0)
}

/// Returns `true` iff both `FastFilesEngine` and `FastFilesIndexSvc` Authenticode
/// SHA-1 leaf thumbprints are configured to non-zero values.
pub fn are_pinned_signatures_configured() -> bool {
    !is_placeholder_thumbprint(&ENGINE_THUMBPRINT)
        && !is_placeholder_thumbprint(&INDEX_SVC_THUMBPRINT)
}

/// Formats a 20-byte thumbprint as 40 uppercase hexadecimal characters.
pub fn thumbprint_to_hex(thumbprint: &Thumbprint) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(thumbprint.len() * 2);
    for &byte in thumbprint {
        out.push(HEX[((byte >> 4) & 0x0F) as usize] as char);
        out.push(HEX[(byte & 0x0F) as usize] as char);
    }
    out
}

/// Constant-time comparison of two 20-byte SHA-1 thumbprints without early exit.
pub fn constant_time_thumbprint_equal(left: &Thumbprint, right: &Thumbprint) -> bool {
    let mut diff: u8 = 0;
    for i in 0..left.len() {
        diff |= left[i] ^ right[i];
    }
    diff == 0
}
