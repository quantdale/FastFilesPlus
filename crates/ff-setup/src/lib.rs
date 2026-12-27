//! Security descriptors, ACLs, Authenticode pinning, package trust, and setup helpers.

mod win32_util;

pub mod authenticode;
pub mod group_setup;
pub mod hardened_directory;
pub mod identifiers;
pub mod install_dir_acl;
pub mod package_trust;
pub mod peer_image_match;
pub mod pinned_signatures;
pub mod scheduled_task;
pub mod security_descriptors;
pub mod service_registration;
pub mod service_stop_policy;
pub mod setup_result;

#[cfg(test)]
mod tests;

pub use pinned_signatures::{IS_RELEASE_TEST_BUILD, are_pinned_signatures_configured};
