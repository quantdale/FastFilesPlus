#![forbid(unsafe_code)]

//! Pure-Rust, zero-unsafe parsers for untrusted raw NTFS MFT and USN journal bytes.

pub mod mft;
pub mod usn;
