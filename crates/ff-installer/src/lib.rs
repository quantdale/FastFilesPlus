//! Installation, upgrade, rollback, and uninstall logic for `FastFilesSetup`.

mod win32_util;

pub mod install_lifecycle;
pub mod install_steps;
pub mod scratch_path;

pub mod installer {
    pub use crate::install_lifecycle::*;
    pub use crate::install_steps::*;
    pub use crate::scratch_path::*;
}
